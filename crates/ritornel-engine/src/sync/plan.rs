//! The plan: what is wanted, what was seen and what was recorded, compared.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::{
    DeviceAmount, DeviceAttentionCode, DeviceBasis, DeviceByRule, DeviceChoice, DeviceCount,
    DeviceCounts, DeviceFigures, DeviceHow, DeviceRoom, DeviceSpace, DeviceWhenFull, Format,
    SyncActionKind as Kind, SyncActionReason as Reason,
};
use ritornel_device::mounted::{folded, on_disk as takes};
use ritornel_device::{
    MetadataMode, Object, ObjectKey, ObjectKeyKind, ObjectPath, Signature, Storage,
};
use unicode_normalization::UnicodeNormalization;

use super::estimate::{FileSize, Speed};
use super::names::{Allocator, Names, Naming, file_name};
use super::subset::Unit;
use crate::Id;
use crate::transcode::{Changed, Codec, ProjectionKey};

/// A track that is wanted.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// Its appearance's row.
    pub appearance: i64,
    /// Its appearance.
    pub id: Id,
    /// The record it is on.
    pub album: Option<Id>,
    /// What its file is named after.
    pub names: Names,
    /// The file it is written as.
    pub file: Result<Made, Unmade>,
}

/// Why a track has no file to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmade {
    /// The library has no copy of it.
    NoMaster,
    /// No copy is in a format the device plays, or may be made into one.
    NoFormat,
}

/// The file a track is written as.
#[derive(Debug, Clone, PartialEq)]
pub struct Made {
    /// What it is told by.
    pub key: ProjectionKey,
    /// The codec of its audio.
    pub codec: Codec,
    /// How its audio is made.
    pub how: DeviceHow,
    /// What it comes to.
    pub size: FileSize,
    /// How much audio there is to encode first: none where it is sent as it
    /// is, or the encode is in the cache.
    pub encode_ms: u64,
    /// The master's source item, by its row.
    pub item: i64,
    /// The revision of it, by its row.
    pub revision: i64,
    /// The master's format.
    pub from: Format,
    /// The file's.
    pub to: Format,
}

/// A file Ritornel wrote, as the library recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    /// Its row.
    pub object: i64,
    /// The appearance it is of, as it is now.
    pub appearance: i64,
    /// That appearance.
    pub id: Id,
    /// The record it is on.
    pub album: Option<Id>,
    /// What identifies it on the device.
    pub object_key: ObjectKey,
    /// What it was written as.
    pub key: ProjectionKey,
    /// What it is recognised by.
    pub signature: Signature,
}

/// Of the files one appearance has on a device, the one that is its own: the
/// one that is as it would be written now, or at least has that audio, and of
/// those the last that was written. A replacement cut short before the old
/// file went leaves two.
pub(super) fn canonical<'a>(
    of: impl Iterator<Item = &'a Baseline>,
    wanted: Option<&ProjectionKey>,
) -> Option<&'a Baseline> {
    of.max_by_key(|baseline| {
        let same = wanted.is_some_and(|key| *key == baseline.key);
        let same_audio = wanted.is_some_and(|key| key.same_audio(&baseline.key));
        (same, same_audio, baseline.object)
    })
}

/// Whether what a file was made from is there to make it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Master {
    /// It is in the library and on disk.
    Here,
    /// It is in the library, and its folder cannot be reached now.
    Unreachable,
    /// It is in the library no more, or its folder has lost it.
    Gone,
}

/// What an inventory found, and what was asked for by key after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    /// Every object under the music root.
    pub objects: Vec<Object>,
    /// What each key asked for directly turned out to be.
    pub asked: BTreeMap<ObjectKey, Option<Object>>,
    /// Signatures by key. A requested signature that could not be read is `None`.
    pub signed: BTreeMap<ObjectKey, Option<Signature>>,
}

impl Seen {
    /// Open file lifetimes contradicted by this inventory. A play at one of
    /// these keys cannot safely be credited to the file Ritornel wrote.
    pub fn changed_objects(&self, baselines: &[Baseline]) -> BTreeSet<i64> {
        let listed = Listed::of(&self.objects);
        baselines
            .iter()
            .filter_map(|baseline| {
                let object = listed
                    .at(&baseline.object_key)
                    .or_else(|| self.asked.get(&baseline.object_key)?.as_ref())?;
                (!self.matches(baseline, object)).then_some(baseline.object)
            })
            .collect()
    }

    /// Folded relative paths (`mounted::folded`) that cannot safely be credited
    /// to a single managed file from this inventory:
    /// - Any folded key shared by two distinct raw path spellings in
    ///   `self.objects` (including NFC/NFD pairs on normalization-sensitive
    ///   volumes and unmanaged files colliding with managed files, such as
    ///   `Masse.mp3` beside `Maße.mp3`). `self.asked` is excluded so a
    ///   case-only rename found via case-insensitive `stat` never makes one
    ///   physical file look like two.
    /// - Any open baseline in `baselines` that is genuinely absent (neither in
    ///   `self.objects` nor confirmed present via `self.asked`) while a live
    ///   file in `self.objects` shares its folded key (e.g. managed `Maße.mp3`
    ///   removed and unrelated `Masse.mp3` present).
    pub fn ambiguous_folded_paths(&self, baselines: &[Baseline]) -> BTreeSet<String> {
        let mut by_folded: HashMap<String, &str> = HashMap::new();
        let mut ambiguous = BTreeSet::new();
        for object in &self.objects {
            let ObjectKey::Path(path) = &object.key else {
                continue;
            };
            let raw = path.as_str();
            let key = folded(raw);
            if *by_folded.entry(key.clone()).or_insert(raw) != raw {
                ambiguous.insert(key);
            }
        }
        let listed = Listed::of(&self.objects);
        for baseline in baselines {
            let ObjectKey::Path(path) = &baseline.object_key else {
                continue;
            };
            let present = listed.at(&baseline.object_key).is_some()
                || self
                    .asked
                    .get(&baseline.object_key)
                    .and_then(Option::as_ref)
                    .is_some();
            if !present {
                let key = folded(path.as_str());
                if by_folded.contains_key(&key) {
                    ambiguous.insert(key);
                }
            }
        }
        ambiguous
    }

    /// Keys of present baselines verified unchanged by this inventory and its
    /// signatures. A doubted key is verified only when its signature matched.
    pub fn verified_keys<'a>(
        &self,
        baselines: &'a [Baseline],
        doubted: &BTreeSet<ObjectKey>,
    ) -> HashSet<&'a ObjectKey> {
        let listed = Listed::of(&self.objects);
        baselines
            .iter()
            .filter(|baseline| {
                let Some(object) = listed
                    .at(&baseline.object_key)
                    .or_else(|| self.asked.get(&baseline.object_key)?.as_ref())
                else {
                    return false;
                };
                if doubted.contains(&baseline.object_key)
                    && !self.signed.contains_key(&baseline.object_key)
                {
                    return false;
                }
                self.matches(baseline, object)
            })
            .map(|baseline| &baseline.object_key)
            .collect()
    }

    fn matches(&self, baseline: &Baseline, object: &Object) -> bool {
        object.bytes == baseline.signature.bytes
            && self
                .signed
                .get(&baseline.object_key)
                .is_none_or(|found| *found == Some(baseline.signature))
    }

    /// What a device that is away held when it was last seen, as far as is
    /// recorded: every file Ritornel wrote, and the others its last
    /// inventory listed.
    pub fn as_recorded(baselines: &[Baseline], others: Vec<Object>) -> Self {
        let written = baselines.iter().map(|baseline| Object {
            key: baseline.object_key.clone(),
            path: baseline.object_key.to_storage(),
            bytes: baseline.signature.bytes,
            modified_ms: None,
        });
        Self {
            objects: written.chain(others).collect(),
            ..Self::default()
        }
    }
}

/// A choice on a conflict, bound to the device's file as it was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The conflict.
    pub action: Id,
    /// What the device's file was told by.
    pub signature: String,
    pub choice: DeviceChoice,
    /// Whether the library had a file to put in its place as it was made. If
    /// so, to keep the library's was no word to remove the last copy.
    pub offered: bool,
}

/// The settings a plan is made by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// What is kept free. `None` is the larger of 1% and 256 MB.
    pub reserve_bytes: Option<u64>,
    /// The most an always-present folder may hold.
    pub limit_bytes: Option<u64>,
    /// What happens when what is wanted does not fit.
    pub when_full: DeviceWhenFull,
}

const RESERVE_BYTES: u64 = 256_000_000;

impl Settings {
    /// What is kept free on this storage.
    pub fn reserve(&self, storage: &Storage) -> u64 {
        self.reserve_bytes
            .unwrap_or_else(|| RESERVE_BYTES.max(storage.total_bytes / 100))
    }
}

/// Everything a plan is made from.
#[derive(Clone, Copy)]
pub struct Inputs<'a> {
    /// The target, which its actions are named by.
    pub target: Id,
    /// How the device names its objects across sessions.
    pub key_kind: ObjectKeyKind,
    /// Where the device reads track tags and cover art from.
    pub metadata_mode: MetadataMode,
    /// What its paths are held to.
    pub naming: Naming<'a>,
    /// What is wanted, in claim order.
    pub units: &'a [Unit],
    /// Every track of them, by its appearance's row.
    pub tracks: &'a HashMap<i64, Track>,
    /// What the library recorded it wrote.
    pub baselines: &'a [Baseline],
    /// What was seen.
    pub seen: &'a Seen,
    /// Whether that was in this session.
    pub basis: DeviceBasis,
    /// The room there is.
    pub storage: Storage,
    pub settings: Settings,
    /// The choices on conflicts there were.
    pub choices: &'a [Choice],
    /// How fast it goes.
    pub speed: Speed,
    /// Whether what an appearance is made from is there now, asked only of
    /// one whose file would be written or removed.
    pub master: &'a dyn Fn(i64) -> Master,
}

impl std::fmt::Debug for Inputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inputs")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// Both sides of a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The library's file, where it has one to write.
    pub library_bytes: Option<u64>,
    /// The device's.
    pub device_bytes: u64,
    /// When the device says it was changed.
    pub device_ms: Option<i64>,
    /// What the device's is told by. `None` where it was not read, and no
    /// choice can be made.
    pub signature: Option<Signature>,
    /// The choice made, where it is of this file.
    pub choice: Option<DeviceChoice>,
}

/// Where an action's file goes or lives on the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// A known key on the device: a path on a mounted volume, or an existing
    /// persistent ID for a removal, conflict, or blocked baseline.
    Key(ObjectKey),
    /// The device assigns the key when the file is written. Carries a
    /// suggested file name for transports that take one on upload.
    Assigned(ObjectPath),
}

impl Destination {
    /// The path on a mounted volume, or the suggested file name for a
    /// device-assigned write. `None` for a persistent key.
    pub fn upload_path(&self) -> Option<&ObjectPath> {
        match self {
            Self::Key(ObjectKey::Path(path)) | Self::Assigned(path) => Some(path),
            Self::Key(ObjectKey::Persistent(_)) => None,
        }
    }

    /// The key on the device, where it is already known.
    pub fn key(&self) -> Option<&ObjectKey> {
        match self {
            Self::Key(key) => Some(key),
            Self::Assigned(_) => None,
        }
    }
}

/// One action of a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    /// What it is named by: the same in every plan it is in.
    pub id: Id,
    /// What it does.
    pub kind: Kind,
    pub reason: Reason,
    /// The rule that wants it.
    pub rule: Option<Id>,
    /// The appearance.
    pub appearance: Option<i64>,
    pub appearance_id: Option<Id>,
    /// The record it is on.
    pub album: Option<Id>,
    /// Where its file goes, or is.
    pub destination: Option<Destination>,
    /// The file it takes the place of, or removes, by its row and key.
    pub old: Option<(i64, ObjectKey)>,
    /// What that file must be, to be destroyed.
    pub expect_old: Option<Signature>,
    /// What is written.
    pub file: Option<Made>,
    /// Its bytes: of what is written, or of what is removed.
    pub size: FileSize,
    pub conflict: Option<Conflict>,
}

/// Why a file is recorded no longer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Another took its place.
    Replaced,
    /// It was removed.
    Removed,
    /// It is not on the device.
    Missing,
    /// It stays on the device, and is no longer Ritornel's.
    Unmanaged,
}

impl EndReason {
    /// The reason as it is stored.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Replaced => "replaced",
            Self::Removed => "removed",
            Self::Missing => "missing",
            Self::Unmanaged => "unmanaged",
        }
    }
}

/// A record to end, which no action on the device goes with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closing {
    /// The file's row.
    pub object: i64,
    pub reason: EndReason,
}

/// A plan's figures, as the contract has them.
pub type Figures = DeviceFigures;

/// What a sync would do.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Its actions, in the order they are done: removes, replaces that
    /// shrink, replaces that grow, adds, and then those nothing is done of.
    pub actions: Vec<Action>,
    /// The records it ends.
    pub close: Vec<Closing>,
    /// Whether all that is wanted fits.
    pub fits: bool,
    /// What of it does not.
    pub cut: DeviceAmount,
    /// What it does, counted.
    pub counts: DeviceCounts,
    /// The room there is, and after it.
    pub room: DeviceRoom,
    /// Its figures.
    pub figures: Figures,
    /// Its figures without replaces for tags or a picture alone.
    pub figures_skipping_retags: Figures,
    /// What it copies and cuts for each rule.
    pub by_rule: Vec<DeviceByRule>,
    /// What each rule comes to, cut or not.
    pub wanted: Vec<(Id, DeviceAmount)>,
    /// What all rules want together before any space cut, each album and
    /// track counted once.
    pub wanted_total: DeviceAmount,
    /// How many tracks are to be encoded.
    pub encodes_needed: u64,
    /// How many that are to be sent are encoded already.
    pub encodes_cached: u64,
    /// What Ritornel did not write, by path.
    pub unmanaged: Vec<Object>,
    /// How many of those are the system's own sidecars, which a player shows
    /// as broken tracks.
    pub sidecars: u64,
    /// How many files Ritornel wrote are on the device.
    pub managed: u64,
    /// How many were gone from it, or are wanted no more.
    pub missing_or_unwanted: u64,
}

impl Plan {
    /// What tells this plan from one that does anything else. It says
    /// nothing of bytes, which are better known as encodes are made, nor of
    /// free space, which moves by itself.
    pub fn fingerprint(&self) -> blake3::Hash {
        let mut hasher = blake3::Hasher::new();
        let mut add = |text: String| {
            hasher.update(&(text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        };
        for action in &self.actions {
            add(format!(
                "{} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
                action.id,
                action.reason,
                action.rule,
                action.destination,
                action.old,
                action.expect_old,
                action.file.as_ref().map(|file| file.key),
                action
                    .conflict
                    .as_ref()
                    .map(|conflict| (conflict.signature, conflict.choice)),
            ));
        }
        for closing in &self.close {
            add(format!("{closing:?}"));
        }
        add(format!(
            "{} {} {}",
            self.fits, self.cut.tracks, self.cut.albums
        ));
        hasher.finalize()
    }

    /// The actions a run does, in order: those that write to the device,
    /// without replaces for tags or a picture alone where `skip_retags`.
    pub fn to_do(&self, skip_retags: bool) -> impl Iterator<Item = &Action> {
        self.actions.iter().filter(move |action| {
            matches!(
                action.kind,
                Kind::Add | Kind::Replace | Kind::Retag | Kind::Remove
            ) && !(skip_retags && is_retag(action))
        })
    }
}

fn is_retag(action: &Action) -> bool {
    action.kind == Kind::Replace && matches!(action.reason, Reason::Tags | Reason::Cover)
}

/// What a signature is written as, for a choice to name: the length and the
/// digest of what was sampled.
pub fn signature_text(signature: &Signature) -> String {
    format!("{}:{:?}", signature.bytes, signature.sampled)
}

/// What a plan needs read of the device after its inventory: the files the
/// library recorded and the inventory did not list, to ask for by key, and
/// those whose length differs or that an earlier run found to be other than
/// recorded (`doubted`, by key), to sign.
pub fn reads_needed(
    baselines: &[Baseline],
    objects: &[Object],
    doubted: &BTreeSet<ObjectKey>,
) -> (Vec<ObjectKey>, Vec<ObjectKey>) {
    let listed = Listed::of(objects);
    let in_the_way: HashSet<String> = objects
        .iter()
        .filter_map(|one| match &one.key {
            ObjectKey::Path(path) => Some(folded(path.as_str())),
            ObjectKey::Persistent(_) => None,
        })
        .collect();
    let (mut ask, mut sign) = (Vec::new(), Vec::new());
    for baseline in baselines {
        let key = &baseline.object_key;
        match listed.at(key) {
            // What was found above it says that it is not there.
            None if matches!(key, ObjectKey::Path(path) if obstructed_by(&in_the_way, path.as_str())) =>
                {}
            None => ask.push(key.clone()),
            Some(object) if object.bytes != baseline.signature.bytes || doubted.contains(key) => {
                sign.push(key.clone());
            }
            Some(_) => {}
        }
    }
    (ask, sign)
}

/// Whether a replace writes after it deletes: there is no room for both.
pub fn delete_first(storage: &Storage, reserve_bytes: u64, new_bytes: u64) -> bool {
    storage.free_bytes < takes(new_bytes, storage.cluster_bytes).saturating_add(reserve_bytes)
}

/// Objects by key. A mounted volume may give a path in another composition
/// than it was written in; persistent keys match exactly.
struct Listed<'a> {
    exact: HashMap<&'a ObjectKey, &'a Object>,
    composed_paths: HashMap<String, &'a Object>,
}

impl<'a> Listed<'a> {
    fn of(objects: &'a [Object]) -> Self {
        Self {
            exact: objects.iter().map(|object| (&object.key, object)).collect(),
            composed_paths: objects
                .iter()
                .filter_map(|object| match &object.key {
                    ObjectKey::Path(path) => Some((path.as_str().nfc().collect(), object)),
                    ObjectKey::Persistent(_) => None,
                })
                .collect(),
        }
    }

    fn at(&self, key: &ObjectKey) -> Option<&'a Object> {
        if let Some(object) = self.exact.get(key) {
            return Some(object);
        }
        if let ObjectKey::Path(path) = key {
            let composed: String = path.as_str().nfc().collect();
            return self.composed_paths.get(&composed).copied();
        }
        None
    }
}

/// Where a file the library recorded is now.
#[derive(Debug, Clone, Copy)]
enum There<'a> {
    Present(&'a Object),
    Absent,
    /// It was not listed, and not asked for: nothing is said of it.
    Unknown,
}

/// What becomes of one file the library recorded, whether or not it is
/// wanted.
#[derive(Debug, Clone)]
enum Standing {
    /// As it was written.
    Same,
    /// Something else is in its place.
    Changed(Conflict),
    /// Something else, and the library's is to take its place.
    Overruled(Signature),
    Absent,
    /// It is no longer Ritornel's.
    Dropped,
    Unknown,
}

impl Standing {
    /// What the file is that is there, of one that is the same or overruled.
    fn held(&self, baseline: &Baseline) -> Signature {
        match self {
            Self::Overruled(found) => *found,
            _ => baseline.signature,
        }
    }
}

/// What is done of a wanted track, when its unit is taken.
#[derive(Debug, Clone)]
enum Wanted {
    Nothing,
    Add(Destination),
    Replace {
        reason: Reason,
        destination: Destination,
        expect_old: Signature,
    },
    Retag {
        reason: Reason,
        expect_old: Signature,
    },
    Blocked(Reason),
    Conflict,
}

/// Whether a file at `path` would be where one of these is, or under one: a
/// file in the place of a folder is as much in the way.
fn blocked_by(files: &HashSet<String>, path: &str) -> bool {
    files.contains(&folded(path)) || obstructed_by(files, path)
}

/// Whether one of these is where a folder above `path` would be.
fn obstructed_by(files: &HashSet<String>, path: &str) -> bool {
    let path = folded(path);
    path.match_indices('/')
        .filter_map(|(at, _)| path.get(..at))
        .any(|folder| files.contains(folder))
}

/// Path allocator and folded unmanaged-path index for path-keyed devices.
struct Paths<'a> {
    allocator: Allocator<'a>,
    in_the_way: HashSet<String>,
}

impl Paths<'_> {
    fn allocate(&mut self, names: &Names, extension: &str, id: Id) -> Result<Destination, Wanted> {
        match self
            .allocator
            .allocate(names, extension, id)
            .filter(|path| !blocked_by(&self.in_the_way, path))
            .and_then(ObjectPath::new)
        {
            Some(path) => Ok(Destination::Key(ObjectKey::Path(path))),
            // What is there is left, and nothing is written beside it.
            None => Err(Wanted::Blocked(Reason::PathTaken)),
        }
    }
}

/// A plan being made.
struct Making<'a> {
    inputs: Inputs<'a>,
    /// Each baseline, in order, and how it stands.
    standing: Vec<(&'a Baseline, Standing)>,
    /// Which of them is each appearance's.
    of_appearance: HashMap<i64, usize>,
    /// What each wanted track comes to.
    wanted: HashMap<i64, Wanted>,
    masters: std::cell::RefCell<HashMap<i64, Master>>,
}

impl<'a> Making<'a> {
    fn master(&self, appearance: i64) -> Master {
        *self
            .masters
            .borrow_mut()
            .entry(appearance)
            .or_insert_with(|| (self.inputs.master)(appearance))
    }

    fn cluster(&self) -> u64 {
        self.inputs.storage.cluster_bytes
    }

    fn baseline(&self, appearance: i64) -> Option<&(&'a Baseline, Standing)> {
        self.standing.get(*self.of_appearance.get(&appearance)?)
    }

    fn action_id(&self, kind: Kind, what: &str) -> Id {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"ritornel-sync-action");
        hasher.update(self.inputs.target.as_bytes());
        hasher.update(format!("{kind:?} {what}").as_bytes());
        let digest = hasher.finalize();
        Id::from_bytes(digest.as_bytes().first_chunk().copied().unwrap_or_default())
    }

    /// The choice on a conflict, where it is of the file there is now.
    fn choice(&self, path: &str, signature: Option<Signature>) -> Option<&'a Choice> {
        let id = self.action_id(Kind::Conflict, path);
        let signature = signature_text(&signature?);
        self.inputs
            .choices
            .iter()
            .rev()
            .find(|choice| choice.action == id && choice.signature == signature)
    }

    /// How each file the library recorded stands.
    fn stand(&mut self) {
        let listed = Listed::of(&self.inputs.seen.objects);
        let in_the_way: HashSet<String> = self
            .inputs
            .seen
            .objects
            .iter()
            .filter_map(|one| match &one.key {
                ObjectKey::Path(path) => Some(folded(path.as_str())),
                ObjectKey::Persistent(_) => None,
            })
            .collect();
        let mut order: Vec<&'a Baseline> = self.inputs.baselines.iter().collect();
        order.sort_by(|a, b| a.object_key.cmp(&b.object_key));
        for baseline in order {
            let key = &baseline.object_key;
            let there = match listed.at(key) {
                Some(object) => There::Present(object),
                None => match self.inputs.seen.asked.get(key) {
                    Some(Some(object)) => There::Present(object),
                    Some(None) => There::Absent,
                    None if matches!(key, ObjectKey::Path(path) if obstructed_by(&in_the_way, path.as_str())) => {
                        There::Absent
                    }
                    None => There::Unknown,
                },
            };
            let standing = match there {
                There::Absent => Standing::Absent,
                There::Unknown => Standing::Unknown,
                There::Present(object) => {
                    let signature = self.inputs.seen.signed.get(key).copied().flatten();
                    let same = self.inputs.seen.matches(baseline, object);
                    let key_text = key.to_storage();
                    let choice = self.choice(&key_text, signature);
                    match (choice.map(|choice| choice.choice), signature) {
                        _ if same => Standing::Same,
                        (Some(DeviceChoice::KeepDevice), _) => Standing::Dropped,
                        (Some(DeviceChoice::KeepLibrary), Some(found)) => {
                            Standing::Overruled(found)
                        }
                        (choice, _) => Standing::Changed(Conflict {
                            library_bytes: None,
                            device_bytes: object.bytes,
                            device_ms: object.modified_ms,
                            signature,
                            choice,
                        }),
                    }
                }
            };
            self.standing.push((baseline, standing));
        }
        let mut by_appearance: HashMap<i64, Vec<(usize, &'a Baseline)>> = HashMap::new();
        for (at, (baseline, standing)) in self.standing.iter().enumerate() {
            // A file that stays the device's is no one's baseline.
            if !matches!(standing, Standing::Dropped) {
                by_appearance
                    .entry(baseline.appearance)
                    .or_default()
                    .push((at, baseline));
            }
        }
        for (appearance, files) in by_appearance {
            let key = self
                .inputs
                .tracks
                .get(&appearance)
                .and_then(|track| track.file.as_ref().ok())
                .map(|file| &file.key);
            let own = canonical(files.iter().map(|(_, baseline)| *baseline), key);
            if let Some((at, _)) = files
                .iter()
                .find(|(_, baseline)| own.is_some_and(|own| own.object == baseline.object))
            {
                self.of_appearance.insert(appearance, *at);
            }
        }
    }

    /// The objects Ritornel did not write, or no longer manages.
    fn unmanaged(&self) -> Vec<&'a Object> {
        // Two spellings of a path that compose to one text are one file.
        let named = |key: &ObjectKey| (key.kind(), key.to_storage().nfc().collect::<String>());
        let managed: HashSet<_> = self
            .standing
            .iter()
            .filter(|(_, standing)| !matches!(standing, Standing::Dropped))
            .map(|(baseline, _)| named(&baseline.object_key))
            .collect();
        let objects = self.inputs.seen.objects.iter();
        objects
            .filter(|object| !managed.contains(&named(&object.key)))
            .collect()
    }

    /// What every wanted track comes to. Paths are given out in the order of
    /// the appearances, so that none depends on the order things are claimed
    /// in or on what is cut.
    fn want(&mut self, unmanaged: &[&'a Object]) {
        let mut paths = (self.inputs.key_kind == ObjectKeyKind::Path).then(|| Paths {
            allocator: Allocator::new(
                self.inputs.naming,
                self.standing
                    .iter()
                    .filter(|(_, standing)| !matches!(standing, Standing::Dropped))
                    .filter_map(|(baseline, _)| match &baseline.object_key {
                        ObjectKey::Path(path) => Some(path.as_str()),
                        ObjectKey::Persistent(_) => None,
                    }),
                unmanaged.iter().filter_map(|object| match &object.key {
                    ObjectKey::Path(path) => Some(path.as_str()),
                    ObjectKey::Persistent(_) => None,
                }),
            ),
            in_the_way: unmanaged
                .iter()
                .filter_map(|object| match &object.key {
                    ObjectKey::Path(path) => Some(folded(path.as_str())),
                    ObjectKey::Persistent(_) => None,
                })
                .collect(),
        });
        let mut tracks: Vec<&Track> = self
            .inputs
            .units
            .iter()
            .flat_map(|unit| &unit.tracks)
            .filter_map(|track| self.inputs.tracks.get(track))
            .collect();
        tracks.sort_by_key(|track| track.id);
        tracks.dedup_by_key(|track| track.id);
        for track in tracks {
            let wanted = self.want_one(track, paths.as_mut());
            self.wanted.insert(track.appearance, wanted);
        }
    }

    fn want_one(&self, track: &Track, mut paths: Option<&mut Paths<'_>>) -> Wanted {
        let file = match &track.file {
            Ok(file) => file,
            Err(why) => {
                let changed = self
                    .baseline(track.appearance)
                    .is_some_and(|(_, standing)| matches!(standing, Standing::Changed(_)));
                return if changed {
                    Wanted::Conflict
                } else {
                    Wanted::Blocked(match why {
                        Unmade::NoMaster => Reason::NoMaster,
                        Unmade::NoFormat => Reason::NoFormat,
                    })
                };
            }
        };
        let written = |done: Wanted| match self.master(track.appearance) {
            Master::Here => done,
            Master::Unreachable => Wanted::Blocked(Reason::MasterUnavailable),
            Master::Gone => Wanted::Blocked(Reason::NoMaster),
        };
        let extension = file.codec.extension();
        let next_destination = |paths: &mut Option<&mut Paths<'_>>| -> Result<Destination, Wanted> {
            match paths.as_deref_mut() {
                Some(paths) => paths.allocate(&track.names, extension, track.id),
                None => file_name(&track.names, extension)
                    .map(Destination::Assigned)
                    .ok_or(Wanted::Blocked(Reason::NoFormat)),
            }
        };
        let Some((baseline, standing)) = self.baseline(track.appearance) else {
            return match next_destination(&mut paths) {
                Ok(destination) => written(Wanted::Add(destination)),
                Err(blocked) => blocked,
            };
        };
        let mut replace = |reason: Reason, expect_old: Signature| {
            let destination = match &baseline.object_key {
                ObjectKey::Path(old_path) => {
                    let same_format = old_path
                        .as_str()
                        .rsplit_once('.')
                        .and_then(|(_, end)| Codec::named(end))
                        == Some(file.codec);
                    // Its path was chosen once and stays, but for its format.
                    if same_format {
                        Destination::Key(baseline.object_key.clone())
                    } else {
                        match next_destination(&mut paths) {
                            Ok(destination) => destination,
                            Err(blocked) => return blocked,
                        }
                    }
                }
                // A persistent-key device assigns a new ID on upload.
                ObjectKey::Persistent(_) => match next_destination(&mut paths) {
                    Ok(destination) => destination,
                    Err(blocked) => return blocked,
                },
            };
            written(Wanted::Replace {
                reason,
                destination,
                expect_old,
            })
        };
        match standing {
            Standing::Unknown => Wanted::Nothing,
            Standing::Changed(_) => Wanted::Conflict,
            Standing::Overruled(found) => replace(Reason::ChangedOnDevice, *found),
            Standing::Same => match file.key.changed_since(&baseline.key) {
                None => Wanted::Nothing,
                Some(changed) => {
                    let reason = match changed {
                        Changed::Audio => Reason::Audio,
                        Changed::Format => Reason::Format,
                        Changed::Tags => Reason::Tags,
                        Changed::Cover => Reason::Cover,
                    };
                    if self.inputs.metadata_mode == MetadataMode::OutOfBand
                        && matches!(changed, Changed::Tags | Changed::Cover)
                    {
                        Wanted::Retag {
                            reason,
                            expect_old: baseline.signature,
                        }
                    } else {
                        replace(reason, baseline.signature)
                    }
                }
            },
            // It goes back where it was, unless it has another name now.
            Standing::Absent | Standing::Dropped => {
                let reuse = match (&baseline.object_key, paths.as_deref()) {
                    (ObjectKey::Path(old_path), Some(paths)) => {
                        old_path.as_str().ends_with(&format!(".{extension}"))
                            && !blocked_by(&paths.in_the_way, old_path.as_str())
                    }
                    _ => false,
                };
                if reuse {
                    written(Wanted::Add(Destination::Key(baseline.object_key.clone())))
                } else {
                    match next_destination(&mut paths) {
                        Ok(destination) => written(Wanted::Add(destination)),
                        Err(blocked) => blocked,
                    }
                }
            }
        }
    }

    /// What a wanted track's file takes, when its unit is taken. A file that
    /// stays whatever is chosen is counted apart, by [`Self::stays`].
    fn cost(&self, appearance: i64) -> u64 {
        let new = || {
            self.inputs
                .tracks
                .get(&appearance)
                .and_then(|track| track.file.as_ref().ok())
                .map_or(0, |file| takes(file.size.bytes, self.cluster()))
        };
        match self.wanted.get(&appearance) {
            Some(Wanted::Add(_) | Wanted::Replace { .. }) => new(),
            Some(Wanted::Nothing | Wanted::Retag { .. }) => {
                self.baseline(appearance).map_or(0, |(baseline, _)| {
                    takes(baseline.signature.bytes, self.cluster())
                })
            }
            _ => 0,
        }
    }

    /// What a file the library recorded takes and cannot be made to give up:
    /// one that is in conflict, or that is blocked, or that is not wanted and
    /// cannot be removed.
    fn stays(&self, at: usize, taken: &HashSet<i64>) -> u64 {
        let Some((baseline, standing)) = self.standing.get(at) else {
            return 0;
        };
        let mine = self.of_appearance.get(&baseline.appearance) == Some(&at);
        let wanted = self
            .wanted
            .get(&baseline.appearance)
            .filter(|_| mine && taken.contains(&baseline.appearance));
        let blocked = matches!(wanted, Some(Wanted::Blocked(_) | Wanted::Conflict));
        let bytes = match standing {
            Standing::Changed(conflict) => conflict.device_bytes,
            Standing::Same | Standing::Overruled(_) if blocked => standing.held(baseline).bytes,
            Standing::Same | Standing::Overruled(_) if wanted.is_none() => {
                let held = standing.held(baseline);
                match self.unwanted(baseline, held) {
                    Unwanted::Remove => 0,
                    _ => held.bytes,
                }
            }
            Standing::Unknown if wanted.is_none() => baseline.signature.bytes,
            _ => 0,
        };
        takes(bytes, self.cluster())
    }

    /// What is done of a file that is not wanted, and is there as it was
    /// written, or was changed and is to give way to the library's.
    fn unwanted(&self, baseline: &Baseline, held: Signature) -> Unwanted {
        match self.master(baseline.appearance) {
            Master::Here => Unwanted::Remove,
            Master::Unreachable => Unwanted::Keep,
            // Only a person says that the last copy goes. One who chose the
            // library's file in its place did not, and is asked again.
            Master::Gone => {
                let choice = self.choice(&baseline.object_key.to_storage(), Some(held));
                match choice.map(|one| (one.choice, one.offered)) {
                    Some((DeviceChoice::KeepLibrary, false)) => Unwanted::Remove,
                    Some((DeviceChoice::KeepLibrary, true)) => Unwanted::Conflict(None),
                    Some((DeviceChoice::KeepDevice, _)) => Unwanted::Drop,
                    skipped => Unwanted::Conflict(skipped.map(|(choice, _)| choice)),
                }
            }
        }
    }
}

enum Unwanted {
    Remove,
    Keep,
    Drop,
    Conflict(Option<DeviceChoice>),
}

impl Plan {
    /// Makes the plan.
    pub fn of(inputs: &Inputs<'_>) -> Self {
        let mut making = Making {
            inputs: *inputs,
            standing: Vec::new(),
            of_appearance: HashMap::new(),
            wanted: HashMap::new(),
            masters: std::cell::RefCell::default(),
        };
        making.stand();
        let unmanaged = making.unmanaged();
        making.want(&unmanaged);
        let cut = making.cut();
        making.finish(&unmanaged, &cut)
    }
}

/// What fits.
struct Cut {
    /// How many units are taken.
    units: usize,
    /// Every appearance of them.
    taken: HashSet<i64>,
    room: i128,
    /// What all that is wanted takes.
    needed: i128,
    reserve: u64,
    managed: u64,
}

impl Making<'_> {
    /// The strict prefix of what is wanted that fits: the first unit that
    /// does not ends it. What cannot be removed takes from the room, and
    /// cutting a unit may leave more of that, so it is asked again until it
    /// stands.
    fn cut(&self) -> Cut {
        let storage = &self.inputs.storage;
        let reserve = self.inputs.settings.reserve(storage);
        let managed: u64 = self
            .standing
            .iter()
            .map(|(baseline, standing)| match standing {
                Standing::Changed(conflict) => conflict.device_bytes,
                Standing::Overruled(found) => found.bytes,
                Standing::Same | Standing::Unknown => baseline.signature.bytes,
                Standing::Absent | Standing::Dropped => 0,
            })
            .map(|bytes| takes(bytes, self.cluster()))
            .sum();
        let mut room = i128::from(storage.free_bytes) + i128::from(managed) - i128::from(reserve);
        if let Some(limit) = self.inputs.settings.limit_bytes {
            room = room.min(i128::from(limit));
        }
        let costs: Vec<i128> = self
            .inputs
            .units
            .iter()
            .map(|unit| {
                unit.tracks
                    .iter()
                    .map(|track| i128::from(self.cost(*track)))
                    .sum()
            })
            .collect();
        let taken_of = |units: usize| -> HashSet<i64> {
            self.inputs
                .units
                .iter()
                .take(units)
                .flat_map(|unit| unit.tracks.iter().copied())
                .collect()
        };
        let stays = |taken: &HashSet<i64>| -> i128 {
            (0..self.standing.len())
                .map(|at| i128::from(self.stays(at, taken)))
                .sum()
        };
        let everything = taken_of(self.inputs.units.len());
        let needed = costs.iter().sum::<i128>() + stays(&everything);
        let mut units = self.inputs.units.len();
        loop {
            let taken = taken_of(units);
            let left = room - stays(&taken);
            let mut used = 0;
            let fitting = costs
                .iter()
                .take(units)
                .take_while(|cost| {
                    used += **cost;
                    // A unit that takes nothing fits wherever it is.
                    **cost == 0 || used <= left
                })
                .count();
            if fitting == units {
                return Cut {
                    units,
                    taken,
                    room,
                    needed,
                    reserve,
                    managed,
                };
            }
            units = fitting;
        }
    }

    fn finish(&self, unmanaged: &[&Object], cut: &Cut) -> Plan {
        let mut actions = Vec::new();
        let mut close = Vec::new();
        let mut missing_or_unwanted = 0;
        // What stays on the device and is managed no more.
        let mut given_up = 0;
        // What is wanted, in claim order.
        for unit in self.inputs.units.iter().take(cut.units) {
            for appearance in &unit.tracks {
                if let Some(track) = self.inputs.tracks.get(appearance) {
                    actions.extend(self.action_of(track, unit.rule));
                }
            }
        }
        // What was written.
        for (at, (baseline, standing)) in self.standing.iter().enumerate() {
            let wanted = cut.taken.contains(&baseline.appearance)
                && self.of_appearance.get(&baseline.appearance) == Some(&at);
            let end = |reason| Closing {
                object: baseline.object,
                reason,
            };
            match standing {
                Standing::Unknown => {}
                Standing::Dropped => close.push(end(EndReason::Unmanaged)),
                Standing::Absent => {
                    missing_or_unwanted += 1;
                    close.push(end(EndReason::Missing));
                }
                // Its own action says what becomes of it.
                Standing::Same | Standing::Changed(_) | Standing::Overruled(_) if wanted => {}
                Standing::Changed(conflict) => {
                    actions.push(self.conflict(
                        baseline,
                        Reason::ChangedOnDevice,
                        conflict.clone(),
                        None,
                    ));
                }
                Standing::Same | Standing::Overruled(_) => {
                    let held = standing.held(baseline);
                    let changed = matches!(standing, Standing::Overruled(_));
                    missing_or_unwanted += u64::from(!changed);
                    match self.unwanted(baseline, held) {
                        Unwanted::Remove => {
                            let reason = if self.master(baseline.appearance) == Master::Gone {
                                Reason::MasterGone
                            } else if changed {
                                Reason::ChangedOnDevice
                            } else {
                                Reason::NotWanted
                            };
                            actions.push(self.remove(baseline, reason, held));
                        }
                        Unwanted::Keep => {
                            let mut kept = self.remove(baseline, Reason::MasterUnavailable, held);
                            kept.kind = Kind::Blocked;
                            kept.id =
                                self.action_id(Kind::Blocked, &baseline.object_key.to_storage());
                            kept.expect_old = None;
                            actions.push(kept);
                        }
                        Unwanted::Drop => {
                            given_up += takes(held.bytes, self.cluster());
                            close.push(end(EndReason::Unmanaged));
                        }
                        Unwanted::Conflict(choice) => actions.push(self.conflict(
                            baseline,
                            Reason::MasterGone,
                            Conflict {
                                library_bytes: None,
                                device_bytes: held.bytes,
                                device_ms: None,
                                signature: Some(held),
                                choice,
                            },
                            None,
                        )),
                    }
                }
            }
        }
        actions.sort_by_key(|action| match (action.kind, &action.expect_old) {
            (Kind::Remove, _) => 0,
            (Kind::Retag, _) => 1,
            (Kind::Replace, Some(old)) if action.size.bytes <= old.bytes => 2,
            (Kind::Replace, _) => 3,
            (Kind::Add, _) => 4,
            (Kind::Conflict, _) => 5,
            (Kind::Blocked, _) => 6,
        });
        self.figured(
            actions,
            close,
            unmanaged,
            cut,
            missing_or_unwanted,
            given_up,
        )
    }

    fn action_of(&self, track: &Track, rule: Id) -> Option<Action> {
        let file = track.file.as_ref().ok();
        let base = |kind: Kind, reason: Reason, what: &str| Action {
            id: self.action_id(kind, what),
            kind,
            reason,
            rule: Some(rule),
            appearance: Some(track.appearance),
            appearance_id: Some(track.id),
            album: track.album,
            destination: None,
            old: None,
            expect_old: None,
            file: None,
            size: file.map(|file| file.size).unwrap_or_default(),
            conflict: None,
        };
        let baseline = self.baseline(track.appearance);
        match self.wanted.get(&track.appearance)? {
            Wanted::Nothing => None,
            Wanted::Add(destination) => {
                let what = match destination {
                    Destination::Key(key) => key.to_storage(),
                    Destination::Assigned(_) => track.id.to_string(),
                };
                Some(Action {
                    destination: Some(destination.clone()),
                    file: file.cloned(),
                    ..base(Kind::Add, Reason::Rule, &what)
                })
            }
            Wanted::Replace {
                reason,
                destination,
                expect_old,
            } => {
                let (old, _) = baseline?;
                let old_text = old.object_key.to_storage();
                Some(Action {
                    destination: Some(destination.clone()),
                    old: Some((old.object, old.object_key.clone())),
                    expect_old: Some(*expect_old),
                    file: file.cloned(),
                    ..base(Kind::Replace, reason.clone(), &old_text)
                })
            }
            Wanted::Retag { reason, expect_old } => {
                let (old, _) = baseline?;
                let old_text = old.object_key.to_storage();
                Some(Action {
                    destination: Some(Destination::Key(old.object_key.clone())),
                    old: Some((old.object, old.object_key.clone())),
                    expect_old: Some(*expect_old),
                    file: file.cloned(),
                    size: FileSize {
                        bytes: 0,
                        exact: true,
                    },
                    ..base(Kind::Retag, reason.clone(), &old_text)
                })
            }
            Wanted::Blocked(reason) => Some(Action {
                destination: baseline.map(|(old, _)| Destination::Key(old.object_key.clone())),
                ..base(Kind::Blocked, reason.clone(), &track.id.to_string())
            }),
            Wanted::Conflict => {
                let (old, standing) = baseline?;
                let Standing::Changed(conflict) = standing else {
                    return None;
                };
                Some(self.conflict(
                    old,
                    Reason::ChangedOnDevice,
                    Conflict {
                        library_bytes: file.map(|file| file.size.bytes),
                        ..conflict.clone()
                    },
                    Some((track, rule)),
                ))
            }
        }
    }

    fn remove(&self, baseline: &Baseline, reason: Reason, expect_old: Signature) -> Action {
        Action {
            id: self.action_id(Kind::Remove, &baseline.object_key.to_storage()),
            kind: Kind::Remove,
            reason,
            rule: None,
            appearance: Some(baseline.appearance),
            appearance_id: Some(baseline.id),
            album: baseline.album,
            destination: Some(Destination::Key(baseline.object_key.clone())),
            old: Some((baseline.object, baseline.object_key.clone())),
            expect_old: Some(expect_old),
            file: None,
            size: FileSize {
                bytes: expect_old.bytes,
                exact: true,
            },
            conflict: None,
        }
    }

    fn conflict(
        &self,
        baseline: &Baseline,
        reason: Reason,
        conflict: Conflict,
        wanted: Option<(&Track, Id)>,
    ) -> Action {
        Action {
            id: self.action_id(Kind::Conflict, &baseline.object_key.to_storage()),
            kind: Kind::Conflict,
            rule: wanted.map(|(_, rule)| rule),
            file: wanted.and_then(|(track, _)| track.file.clone().ok()),
            size: FileSize {
                bytes: conflict.device_bytes,
                exact: true,
            },
            conflict: Some(conflict),
            expect_old: None,
            ..self.remove(baseline, reason, baseline.signature)
        }
    }

    fn figured(
        &self,
        actions: Vec<Action>,
        close: Vec<Closing>,
        unmanaged: &[&Object],
        cut: &Cut,
        missing_or_unwanted: u64,
        given_up: u64,
    ) -> Plan {
        let cluster = self.cluster();
        let storage = &self.inputs.storage;
        let mut counts = DeviceCounts::default();
        for action in &actions {
            let count: &mut DeviceCount = match (action.kind, &action.reason) {
                (Kind::Add, _) => &mut counts.add,
                (Kind::Replace, Reason::Tags) => &mut counts.replace.tags,
                (Kind::Replace, Reason::Cover) => &mut counts.replace.cover,
                (Kind::Replace, Reason::Format) => &mut counts.replace.format,
                // The device's file was changed: its audio may have been.
                (Kind::Replace, _) => &mut counts.replace.audio,
                (Kind::Retag, _) => &mut counts.retag,
                (Kind::Remove, _) => &mut counts.remove,
                (Kind::Conflict, _) => &mut counts.conflict,
                (Kind::Blocked, _) => &mut counts.blocked,
            };
            count.tracks += 1;
            count.bytes += action.size.bytes;
        }
        let writes = |action: &&Action| matches!(action.kind, Kind::Add | Kind::Replace);
        let space_after = |skip_retags: bool| {
            let (mut gained, mut spent) = (0_u64, 0_u64);
            for action in actions
                .iter()
                .filter(|action| !(skip_retags && is_retag(action)))
            {
                if let Some(old) = action
                    .expect_old
                    .filter(|_| matches!(action.kind, Kind::Replace | Kind::Remove))
                {
                    gained += takes(old.bytes, cluster);
                }
                if writes(&action) {
                    spent += takes(action.size.bytes, cluster);
                }
            }
            (gained, spent)
        };
        let figures = |skip_retags: bool| {
            let done: Vec<&Action> = actions
                .iter()
                .filter(|action| {
                    matches!(
                        action.kind,
                        Kind::Add | Kind::Replace | Kind::Retag | Kind::Remove
                    )
                })
                .filter(|action| !(skip_retags && is_retag(action)))
                .collect();
            let bytes = |exact: Option<bool>| -> u64 {
                done.iter()
                    .copied()
                    .filter(writes)
                    .filter(|action| exact.is_none_or(|exact| action.size.exact == exact))
                    .map(|action| action.size.bytes)
                    .sum()
            };
            let to_copy_bytes = bytes(None);
            let estimated = bytes(Some(false));
            let encode_ms: u64 = done
                .iter()
                .copied()
                .filter(writes)
                .filter_map(|action| action.file.as_ref())
                .map(|file| file.encode_ms)
                .sum();
            let (gained, spent) = space_after(skip_retags);
            Figures {
                to_copy_bytes,
                free_after_bytes: storage
                    .free_bytes
                    .saturating_add(gained)
                    .saturating_sub(spent),
                estimated_ms: self.inputs.speed.estimate_ms(
                    to_copy_bytes,
                    done.len() as u64,
                    encode_ms,
                ),
                exact: estimated == 0,
                estimated_share: if to_copy_bytes == 0 {
                    0.0
                } else {
                    estimated as f64 / to_copy_bytes as f64
                },
            }
        };
        let encodes = |made: bool| {
            let encoded = |file: &Made| file.how != DeviceHow::AsIs;
            actions
                .iter()
                .filter(writes)
                .filter_map(|action| action.file.as_ref())
                .filter(|file| encoded(file) && (file.encode_ms == 0) == made)
                .count() as u64
        };
        let (by_rule, wanted, wanted_total, cut_amount) = self.amounts(&actions, cut);
        let (gained, spent) = space_after(false);
        let unmanaged_bytes: u64 = unmanaged
            .iter()
            .map(|object| takes(object.bytes, cluster))
            .sum();
        let now = DeviceSpace {
            managed_bytes: cut.managed,
            unmanaged_bytes,
            free_bytes: storage.free_bytes,
        };
        let over = cut.needed - cut.room;
        let fits = cut.units == self.inputs.units.len();
        Plan {
            fits,
            cut: cut_amount,
            counts,
            room: DeviceRoom {
                capacity_bytes: storage.total_bytes,
                limit_bytes: self.inputs.settings.limit_bytes,
                reserve_bytes: cut.reserve,
                now,
                after: Some(DeviceSpace {
                    managed_bytes: cut
                        .managed
                        .saturating_sub(gained + given_up)
                        .saturating_add(spent),
                    unmanaged_bytes: unmanaged_bytes + given_up,
                    free_bytes: figures(false).free_after_bytes,
                }),
                over_bytes: (!fits).then(|| u64::try_from(over.max(0)).unwrap_or(u64::MAX)),
                basis: self.inputs.basis,
            },
            figures: figures(false),
            figures_skipping_retags: figures(true),
            by_rule,
            wanted,
            wanted_total,
            encodes_needed: encodes(false),
            encodes_cached: encodes(true),
            unmanaged: {
                let mut unmanaged: Vec<Object> =
                    unmanaged.iter().map(|object| (*object).clone()).collect();
                unmanaged.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.key.cmp(&b.key)));
                unmanaged
            },
            sidecars: unmanaged
                .iter()
                .filter(|object| {
                    matches!(object.key, ObjectKey::Path(_))
                        && object
                            .path
                            .rsplit('/')
                            .next()
                            .is_some_and(|name| name.starts_with("._"))
                })
                .count() as u64,
            managed: self
                .standing
                .iter()
                .filter(|(_, standing)| !matches!(standing, Standing::Absent | Standing::Dropped))
                .count() as u64,
            missing_or_unwanted,
            actions,
            close,
        }
    }

    /// What is copied and cut for each rule, what each wants, what all want
    /// together, and what is cut in all.
    fn amounts(
        &self,
        actions: &[Action],
        cut: &Cut,
    ) -> (
        Vec<DeviceByRule>,
        Vec<(Id, DeviceAmount)>,
        DeviceAmount,
        DeviceAmount,
    ) {
        #[derive(Default)]
        struct Amount {
            albums: BTreeSet<Id>,
            tracks: u64,
            bytes: u64,
        }
        impl Amount {
            fn add(&mut self, album: Option<Id>, bytes: u64) {
                self.albums.extend(album);
                self.tracks += 1;
                self.bytes += bytes;
            }
            fn amount(&self) -> DeviceAmount {
                DeviceAmount {
                    albums: self.albums.len() as u64,
                    tracks: self.tracks,
                    bytes: self.bytes,
                }
            }
        }
        let mut order = Vec::new();
        let mut wanted: HashMap<Id, Amount> = HashMap::new();
        let mut wanted_in_all = Amount::default();
        let mut copied: HashMap<Id, Amount> = HashMap::new();
        let mut left: HashMap<Id, Amount> = HashMap::new();
        let mut left_in_all = Amount::default();
        for (at, unit) in self.inputs.units.iter().enumerate() {
            if !order.contains(&unit.rule) {
                order.push(unit.rule);
            }
            for track in unit
                .tracks
                .iter()
                .filter_map(|track| self.inputs.tracks.get(track))
            {
                let bytes = track.file.as_ref().map_or(0, |file| file.size.bytes);
                wanted.entry(unit.rule).or_default().add(track.album, bytes);
                wanted_in_all.add(track.album, bytes);
                if at >= cut.units {
                    left.entry(unit.rule).or_default().add(track.album, bytes);
                    left_in_all.add(track.album, bytes);
                }
            }
        }
        for action in actions
            .iter()
            .filter(|action| matches!(action.kind, Kind::Add | Kind::Replace))
        {
            if let Some(rule) = action.rule {
                copied
                    .entry(rule)
                    .or_default()
                    .add(action.album, action.size.bytes);
            }
        }
        let amount = |of: &HashMap<Id, Amount>, rule: &Id| {
            of.get(rule).map(Amount::amount).unwrap_or_default()
        };
        (
            order
                .iter()
                .map(|rule| DeviceByRule {
                    sync_rule_id: (*rule).into(),
                    copy: amount(&copied, rule),
                    cut: amount(&left, rule),
                })
                .collect(),
            order
                .iter()
                .map(|rule| (*rule, amount(&wanted, rule)))
                .collect(),
            wanted_in_all.amount(),
            left_in_all.amount(),
        )
    }
}

impl Plan {
    /// Whether any wanted track is blocked because an unmanaged file already
    /// occupies its path on the device.
    pub fn has_path_taken(&self) -> bool {
        self.actions
            .iter()
            .any(|action| action.kind == Kind::Blocked && action.reason == Reason::PathTaken)
    }
}

/// What keeps a sync from starting by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breaker {
    /// Not all that is wanted fits, and the target asks.
    DoesNotFit,
    /// A conflict waits for a choice.
    Conflict,
    /// More files went missing, or are wanted no more, than go by
    /// themselves.
    ManyChanges,
}

impl Breaker {
    /// The typed contract attention code for this breaker.
    pub const fn as_code(self) -> DeviceAttentionCode {
        match self {
            Self::DoesNotFit => DeviceAttentionCode::DoesNotFit,
            Self::Conflict => DeviceAttentionCode::Conflict,
            Self::ManyChanges => DeviceAttentionCode::ManyChanges,
        }
    }
}

/// How many managed files may go missing, or be wanted no more, in one plan
/// that starts by itself: this many, or one in fifty if that is more.
const FEW_CHANGES: u64 = 25;
const ONE_IN: u64 = 50;

/// What keeps a plan from starting by itself.
pub fn breakers(plan: &Plan, settings: &Settings) -> Vec<Breaker> {
    let mut found = Vec::new();
    if !plan.fits && settings.when_full == DeviceWhenFull::Ask {
        found.push(Breaker::DoesNotFit);
    }
    let undecided = plan.actions.iter().any(|action| {
        action
            .conflict
            .as_ref()
            .is_some_and(|conflict| conflict.choice.is_none())
    });
    if undecided {
        found.push(Breaker::Conflict);
    }
    let managed = plan.managed + plan_missing(plan);
    // Compared whole, so that one in fifty is not rounded down.
    if plan.missing_or_unwanted > FEW_CHANGES && plan.missing_or_unwanted * ONE_IN > managed {
        found.push(Breaker::ManyChanges);
    }
    found
}

/// How many files the library recorded are gone from the device.
fn plan_missing(plan: &Plan) -> u64 {
    plan.close
        .iter()
        .filter(|closing| closing.reason == EndReason::Missing)
        .count() as u64
}
