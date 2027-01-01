//! The scan job: walk a root, read what is new or changed, record it, mark
//! what is gone, and resolve the library. See "Scanning and audio hashing"
//! and "Rescans and file moves" in docs/internals/identity.md, and "Jobs and
//! outbox" in docs/internals/server.md.
//!
//! A [`ScanRun`] is one claimed job, advanced a step at a time. Each step
//! is two halves, which is the note's seam between where the file is and
//! the hub: [`ScanRun::prepare`] touches files and no database, and
//! [`ScanRun::commit`] touches the databases and no file. No transaction is
//! open while a file is read.
//!
//! Every library write of the job is one step, and its command ID is
//! derived from the job's ID and the step's number. The library is the
//! checkpoint that matters: a file that was recorded has its size and time
//! stored, so a job that starts again walks the root, finds those files
//! unchanged, and reads only what is left. A step that committed just
//! before a crash, and whose number was never saved, is found by its
//! command ID and counted as done, and its counters are read from what it
//! stored as its result (`StepDelta`). Once the resolver's step has
//! committed, nothing is walked again, and once imported tracks are matched,
//! the scan is finished.
//!
//! The resolver runs at the end, over the whole library, and only if
//! the scan changed something. So a rescan that finds nothing changed
//! writes nothing at all, and takes no library revision. One after a scan
//! that did not succeed runs it all the same, as imported plays may still be
//! to be matched. A library's first scan also runs it on the way, again and
//! again ([`FirstScan`]), so that the library fills from the start. That is no
//! step: it takes no command ID, and a scan taken up again does not look for it.
//!
//! The sidecars found with the audio, such as rip logs and CUE sheets, are
//! read after the audio and before the resolver, and recorded in steps of
//! their own, which do not make the resolver run. Disc layouts are derived
//! on demand in memory from stored sidecars (docs/internals/corrections.md,
//! "Disc layouts").

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use ritornel_contract::{DominantColor, ScanSummary};
use ritornel_domain::layout;
use ritornel_domain::payload::{FolderImage, PAYLOAD_VERSION, Payload, Tag};
use ritornel_domain::{Facts, Policy, Replacement, extract, judge_replacements};
use ritornel_store::ops::unsigned;
use serde::{Deserialize, Serialize};

use crate::jobs::{Job, Progress, step_command};
use crate::local_art::album_folder;
use crate::media::{
    FolderImageRead, MAX_SCAN_COLOR_DECODES, ScanColors, UNAVAILABLE, read_file_with_colors,
    read_folder_image_with_color,
};
use crate::resolver_task::PROJECT_REQUEST;
use crate::scan_store::{Known, KnownSidecar, RecordOp, SIDECARS_METHOD, SidecarOp, Source};
use crate::walk::{Seen, Walked, folder_id, folder_of, read_under, walk};
use crate::{Catalog, Command, Error, Fingerprint, Resolved, ServerStore, WriteRequest};

/// How many milliseconds showing albums is taken to last at least, for the rest after it.
const LEAST_SHOWING_MS: i64 = 33;

/// The most sidecar bytes one step reads and records.
const SIDECAR_BATCH_BYTES: usize = 8 << 20;

/// How a scan runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanSettings {
    /// Files read and written in one step: one library transaction.
    pub batch_files: usize,
    /// Threads that read and hash files.
    pub threads: usize,
    /// The files that a library's first scan reads before it shows albums
    /// ([`FirstScan`]).
    pub show_files: usize,
    /// How many times as long as that took it then rests before it does again.
    pub show_rest: u32,
    /// The most that is held of what was read of files that may have moved,
    /// in bytes, about. One read past it is held by its path and audio hash
    /// alone, and read again when its step is recorded.
    pub staged_bytes: usize,
    /// A fail point for crash tests: the scan stops with
    /// [`Error::FailPoint`] straight after the library commit of this
    /// step, before the step's checkpoint is saved.
    pub fail_after_step: Option<i64>,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self {
            batch_files: 500,
            threads: std::thread::available_parallelism().map_or(4, usize::from),
            show_files: 50,
            show_rest: 30,
            staged_bytes: 64 << 20,
            fail_after_step: None,
        }
    }
}

/// What a scan saves with each step, to carry on from.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Checkpoint {
    #[serde(default)]
    summary: ScanSummary,
    /// Whether the job has recorded file changes whose resolution or
    /// post-resolve import matching has not yet finished.
    #[serde(default)]
    dirty: bool,
    /// Whether all root reads and resolution have finished and only
    /// `Phase::Match` remains.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    matching: bool,
    /// What was judged of replaced audio and is not recorded yet, by item.
    /// The files are judged together, so a scan taken up again keeps what
    /// was judged rather than judge the rest without those recorded.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    verdicts: BTreeMap<i64, Verdict>,
}

/// Whether the item at a path keeps the audio that replaced its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Verdict {
    /// The file it was judged by: its audio, size and time.
    audio: Option<String>,
    size: u64,
    mtime_ms: i64,
    kept: bool,
}

impl Verdict {
    fn of(payload: &Payload, kept: bool) -> Self {
        Self {
            audio: audio_of(payload).map(str::to_owned),
            size: payload.size,
            mtime_ms: payload.mtime_ms,
            kept,
        }
    }
}

/// A file step stores only the counts it changed. The job checkpoint owns
/// cumulative counts and the judgments for the remaining files.
#[derive(Debug, Serialize, Deserialize)]
struct StepDelta {
    counts: ScanSummary,
    dirty: bool,
}

fn combine(a: ScanSummary, b: ScanSummary, op: fn(u64, u64) -> u64) -> ScanSummary {
    ScanSummary {
        files: op(a.files, b.files),
        unchanged: op(a.unchanged, b.unchanged),
        new: op(a.new, b.new),
        changed: op(a.changed, b.changed),
        moved: op(a.moved, b.moved),
        returned: op(a.returned, b.returned),
        retired: op(a.retired, b.retired),
        missing: op(a.missing, b.missing),
        unreadable: op(a.unreadable, b.unreadable),
        bytes_read: op(a.bytes_read, b.bytes_read),
        assignments: op(a.assignments, b.assignments),
        recordings: op(a.recordings, b.recordings),
        releases: op(a.releases, b.releases),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Walk,
    Read,
    Covers,
    Moves,
    Missing,
    Replaced,
    Sidecars,
    Resolve,
    /// The tracks other services named are judged against what the scan
    /// made: after a resolve that wrote anything, when the scan recorded file
    /// changes already projected in the background, and after a scan taken up
    /// again whose resolve had committed.
    Match,
    Done,
}

/// A file at a new path with the audio of an item it may have moved from.
#[derive(Debug)]
struct Arrival {
    seen: Seen,
    /// The hash of its audio.
    audio: String,
    /// What was read of it, unless too much was held already
    /// ([`ScanSettings::staged_bytes`]).
    payload: Option<Payload>,
}

/// Files that are settled together, since what becomes of one depends on
/// the others: those with the same audio, and those that take the place of
/// one another's items. A group is recorded in one transaction, so that a
/// scan cut off and taken up again finds each group whole or not at all,
/// and settles it the same.
#[derive(Debug, Default)]
struct Group {
    /// Files at new paths, each with the item that moved to it.
    arrived: Vec<(Arrival, Option<i64>)>,
    /// Files at known paths that hold other audio: the item at the path,
    /// what was read, and the item that moved there.
    replaced: Vec<(i64, Payload, Option<i64>)>,
    /// Whether a file of it is no longer what was read of it. None of it is
    /// recorded, and the next scan reads it.
    stale: bool,
}

impl Group {
    fn files(&self) -> usize {
        self.arrived.len() + self.replaced.len()
    }

    /// The items that moved.
    fn moved(&self) -> HashSet<i64> {
        let arrived = self.arrived.iter().filter_map(|(_, item)| *item);
        let replaced = self.replaced.iter().filter_map(|(_, _, item)| *item);
        arrived.chain(replaced).collect()
    }

    /// Its files at known paths that are no moves, and are left to be judged
    /// as replaced audio: the item at each path, and what was read.
    fn left(&self) -> impl Iterator<Item = (i64, &Payload)> {
        let moved = self.moved();
        (self.replaced.iter())
            .filter(move |(here, _, item)| item.is_none() && !moved.contains(here))
            .map(|(here, payload, _)| (*here, payload))
    }

    /// What to record of it, with the files left to be judged, counted.
    fn record(self, counted: &mut ScanSummary) -> (Vec<RecordOp>, Vec<(i64, Payload)>) {
        let moved = self.moved();
        let (mut ops, mut left) = (Vec::with_capacity(self.files()), Vec::new());
        counted.moved += moved.len() as u64;
        let mut place = |item: Option<i64>, payload: Payload| match item {
            Some(item) => RecordOp::Move { item, payload },
            None => {
                counted.new += 1;
                RecordOp::New(payload)
            }
        };
        for (arrival, item) in self.arrived {
            ops.extend(arrival.payload.map(|payload| place(item, payload)));
        }
        for (here, payload, item) in self.replaced {
            match item {
                None if !moved.contains(&here) => left.push((here, payload)),
                _ => ops.push(place(item, payload)),
            }
            if item.is_some() && !moved.contains(&here) {
                ops.push(RecordOp::Displace(here));
            }
        }
        counted.retired += (ops.iter())
            .filter(|op| matches!(op, RecordOp::Displace(_)))
            .count() as u64;
        (ops, left)
    }
}

/// The sets of a disjoint-set forest over audio hashes.
#[derive(Default)]
struct Linked {
    index: HashMap<String, usize>,
    parent: Vec<usize>,
}

impl Linked {
    /// The set `hash` is in, named by one of its members.
    fn set(&mut self, hash: &str) -> usize {
        let next = self.parent.len();
        let mut at = *self.index.entry(hash.to_owned()).or_insert(next);
        if at == next {
            self.parent.push(next);
        }
        while let Some(&above) = self.parent.get(at).filter(|above| **above != at) {
            let over = self.parent.get(above).copied().unwrap_or(above);
            if let Some(parent) = self.parent.get_mut(at) {
                *parent = over;
            }
            at = over;
        }
        at
    }

    /// Puts the two hashes in one set.
    fn link(&mut self, one: &str, other: &str) {
        let (one, other) = (self.set(one), self.set(other));
        if let Some(parent) = self.parent.get_mut(one) {
            *parent = other;
        }
    }
}

/// How a library's first scan shows its albums on the way: again and again, each time
/// after a rest that goes by how long the last one took. An early resolve sees part of
/// what is added, and can give one album the ID of another. So nothing is shown early
/// once a person has chosen anything that is kept by such an ID.
#[derive(Debug, Default)]
struct FirstScan {
    /// When it began to read, in Unix milliseconds.
    began_ms: Option<i64>,
    /// When albums were shown last, and how many milliseconds it rests after that: without
    /// end once nothing more is to be shown before the scan's end.
    shown: Option<(i64, i64)>,
}

/// About how much memory a payload holds.
fn weight(payload: &Payload) -> usize {
    let text = |text: &str| size_of::<String>() + text.len();
    let tags: usize = (payload.tags.iter())
        .map(|tag| {
            let values: usize = tag.values.iter().map(|value| text(value)).sum();
            let sub = tag.sub.as_deref().map_or(0, str::len);
            let block = tag.block.as_deref().map_or(0, str::len);
            size_of::<Tag>() + tag.key.len() + sub + block + values
        })
        .sum();
    512 + payload.path.len() + tags + 256 * (payload.pictures.len() + payload.folder_images.len())
}

/// The audio hash of what was read.
fn audio_of(payload: &Payload) -> Option<&str> {
    payload.audio.as_ref().map(|audio| audio.hash.as_str())
}

/// One scan job in progress.
#[derive(Debug)]
pub struct ScanRun {
    job: Job,
    /// What a first scan's rests go by.
    clock: Arc<dyn ritornel_store::Clock>,
    source: Source,
    root: PathBuf,
    settings: ScanSettings,
    phase: Phase,
    step: i64,
    summary: ScanSummary,
    dirty: bool,
    walked: Option<Walked>,
    known: HashMap<String, Known>,
    /// Items a file may have moved from, by audio hash: those whose path
    /// the walk did not find, and those whose path now holds other audio.
    /// Files with that audio, at known paths or new ones, are matched with
    /// them once every file is read ([`ScanRun::settle`]).
    gone_by_audio: HashMap<String, Vec<i64>>,
    gone: Vec<i64>,
    /// The files to read, and how far the reading has got.
    queue: Vec<Seen>,
    cursor: usize,
    batch: Vec<Payload>,
    first: Option<FirstScan>,
    /// Unchanged audio files whose folder images differed from the walk and
    /// need a cover-only check (and revision update if any image changed).
    cover_queue: Vec<Seen>,
    cover_cursor: usize,
    cover_batch: Vec<RecordOp>,
    images: Arc<FolderReads>,
    /// Parent images shared by sibling discs, even in different batches.
    inherited: HashMap<String, FolderImageRead>,
    /// Files whose audio changed at a known path, held until every file is
    /// read: each is then a move, or is judged by the resolver.
    replaced: Vec<(i64, Payload)>,
    /// Files at new paths with the audio of an item a file may have moved
    /// from, held until every file is read: each is then a move, or new.
    arrived: Vec<Arrival>,
    /// How much is held of those files.
    staged: usize,
    /// Whether every file is read and the moves are settled.
    settled: bool,
    /// The groups to record, and those with a file left to be judged, which
    /// are recorded as it is.
    moves: VecDeque<Group>,
    judged: VecDeque<Group>,
    /// How many groups the next step records.
    recording: usize,
    /// What was judged of those files.
    verdicts: BTreeMap<i64, Verdict>,
    /// The sidecars the library has for this source, by path.
    known_sidecars: HashMap<String, KnownSidecar>,
    /// The sidecar files to read: new, or changed since they were read.
    sidecar_queue: Vec<Seen>,
    /// What to record of the sidecars.
    sidecar_ops: Vec<SidecarOp>,
    /// Dominant colours measured (or already stored) for picture hashes seen
    /// in this scan, so repeated covers across tracks decode at most once.
    picture_colors: ScanColors,
    failed: Vec<(String, &'static str, String)>,
    label: Option<String>,
    cancel: Option<crate::JobCancel>,
}

/// Whether `walked` matches `prior` by image file name, size, and modification
/// time.
fn matches_folder_images(prior: &[FolderImage], walked: &[crate::local_art::Candidate]) -> bool {
    prior.len() == walked.len()
        && prior.iter().zip(walked).all(|(known, seen)| {
            known.name == seen.name
                && known.picture.size == seen.file.size
                && known.mtime_ms == seen.file.mtime_ms
        })
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FolderReads {
    by_folder: HashMap<String, Vec<FolderImageRead>>,
    unreadable: Vec<String>,
}

impl FolderReads {
    fn reads(&self, audio: &str) -> &[FolderImageRead] {
        self.by_folder
            .get(folder_of(audio))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn verified(&self, audio: &str, name: &str) -> bool {
        self.reads(audio)
            .iter()
            .any(|read| matches!(read, FolderImageRead::Read(image) if image.name == name))
    }

    /// Retain inaccessible images in their original priority group. A
    /// retained, unchecked image still needs the version 1 upgrade.
    fn resolve(&self, audio: &str, prior: Option<&Known>) -> (Vec<FolderImage>, u32) {
        let mut images = Vec::new();
        let mut version = PAYLOAD_VERSION;
        let mut retain = |image: &FolderImage| {
            if prior.is_some_and(|old| old.unchecked_folder.contains(&image.name)) {
                version = 1;
            }
            image.clone()
        };
        for read in self.reads(audio) {
            match read {
                FolderImageRead::Read(image) => images.push(image.clone()),
                FolderImageRead::Absent => {}
                FolderImageRead::Unavailable { name, .. } => {
                    if let Some(old) = prior
                        .and_then(|old| old.folder_images.iter().find(|image| image.name == *name))
                    {
                        images.push(retain(old));
                    }
                }
            }
        }
        if !self.unreadable.is_empty()
            && let Some(old) = prior
        {
            for image in &old.folder_images {
                let Some(path) = crate::local_art::path(audio, &image.name) else {
                    continue;
                };
                if self
                    .unreadable
                    .binary_search_by(|dir| dir.as_str().cmp(folder_of(&path)))
                    .is_ok()
                {
                    // Local Artwork precedes inherited images. Parent Artwork comes last.
                    let at = if image.name.starts_with("../") {
                        images.len()
                    } else {
                        images.partition_point(|i| !i.name.starts_with("../"))
                    };
                    images.insert(at, retain(image));
                }
            }
        }
        (images, version)
    }

    fn apply(&self, payload: &mut Payload, prior: Option<&Known>) {
        (payload.folder_images, payload.v) = self.resolve(&payload.path, prior);
    }
}

/// Returns the unique unseen folder paths touched by `files`, in order of
/// first appearance.
fn unseen_folders(files: &[Seen], images: &FolderReads) -> Vec<String> {
    let mut unseen = Vec::new();
    let mut seen = HashSet::new();
    for file in files {
        let folder = folder_of(&file.path);
        if !images.by_folder.contains_key(folder) && seen.insert(folder) {
            unseen.push(folder.to_owned());
        }
    }
    unseen
}

/// Shared scan inputs for reading audio files on worker threads.
struct ReadBatchCtx<'a> {
    root: &'a Path,
    images: &'a FolderReads,
    known: &'a HashMap<String, Known>,
    picture_colors: &'a ScanColors,
}

/// Reads files on several threads, and tells `read` of each as it is done.
/// `None` if it was asked to stop.
fn read_batch(
    ctx: &ReadBatchCtx<'_>,
    files: &[Seen],
    threads: usize,
    stop: &AtomicBool,
    read: &mut dyn FnMut(&Payload),
) -> Option<Vec<Payload>> {
    let next = AtomicUsize::new(0);
    let threads = threads.clamp(1, files.len().max(1));
    let (send, done) = mpsc::sync_channel(threads);
    let mut payloads: Vec<(usize, Payload)> = Vec::with_capacity(files.len());
    let (root, images, known, shared_colors) =
        (ctx.root, ctx.images, ctx.known, ctx.picture_colors);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let (send, next) = (send.clone(), &next);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(index).filter(|_| !stop.load(Ordering::Relaxed))
                    else {
                        break;
                    };
                    let mut payload = read_file_with_colors(
                        root,
                        &file.path,
                        file.size,
                        file.mtime_ms,
                        Vec::new(),
                        shared_colors,
                    );
                    images.apply(&mut payload, known.get(&file.path));
                    if send.send((index, payload)).is_err() {
                        break;
                    }
                }
            });
        }
        // The channel closes when every reader has finished.
        drop(send);
        for (index, payload) in done {
            read(&payload);
            payloads.push((index, payload));
        }
    });
    if stop.load(Ordering::Relaxed) || payloads.len() != files.len() {
        return None;
    }
    payloads.sort_by_key(|(index, _)| *index);
    Some(payloads.into_iter().map(|(_, payload)| payload).collect())
}

/// Only colours referenced by this batch, plus the scan's folder reads
/// so the writer can tell freshly read images from retained ones.
#[derive(Default)]
pub(crate) struct BatchPictures {
    pub colors: HashMap<String, DominantColor>,
    pub reads: Arc<FolderReads>,
}

fn pictures_for(scan: &ScanRun, ops: &[RecordOp]) -> BatchPictures {
    let mut hashes: Vec<&str> = Vec::new();
    for op in ops {
        match op {
            RecordOp::New(payload)
            | RecordOp::Update { payload, .. }
            | RecordOp::Move { payload, .. }
            | RecordOp::Retire { payload, .. } => {
                for pic in payload
                    .pictures
                    .iter()
                    .chain(payload.folder_images.iter().map(|image| &image.picture))
                {
                    hashes.push(pic.hash.as_str());
                }
            }
            RecordOp::UpdateFolderImages { folder_images, .. } => {
                for image in folder_images {
                    hashes.push(image.picture.hash.as_str());
                }
            }
            RecordOp::Displace(_) => {}
        }
    }
    BatchPictures {
        colors: scan.picture_colors.copy_for(hashes),
        reads: Arc::clone(&scan.images),
    }
}

/// Reads again what is not held of the files in the first of `groups`, as
/// many as one step records: whole groups, of no more files than a batch,
/// or one larger. A group one of whose files can no longer be read, or is
/// no longer what was first read, is stale, and the file is named
/// in `failed`. It returns how many groups, or `None` if it was asked to
/// stop.
fn fill(
    ctx: &ReadBatchCtx<'_>,
    groups: &mut VecDeque<Group>,
    settings: ScanSettings,
    stop: &AtomicBool,
    failed: &mut Vec<(String, &'static str, String)>,
) -> Option<usize> {
    let (limit, mut count) = (settings.batch_files.max(1), 0);
    let batch = (groups.iter())
        .take_while(|group| {
            let first = count == 0;
            count += group.files();
            first || count <= limit
        })
        .count();
    let files: Vec<Seen> = (groups.iter().take(batch))
        .flat_map(|group| &group.arrived)
        .filter(|(arrival, _)| arrival.payload.is_none())
        .map(|(arrival, _)| arrival.seen.clone())
        .collect();
    if files.is_empty() {
        return Some(batch);
    }
    let read = read_batch(ctx, &files, settings.threads, stop, &mut |_| {})?;
    let mut read = read.into_iter();
    for group in groups.iter_mut().take(batch) {
        for (arrival, _) in &mut group.arrived {
            if arrival.payload.is_some() {
                continue;
            }
            let payload = read.next().filter(|payload| {
                audio_of(payload) == Some(arrival.audio.as_str())
                    && payload.size == arrival.seen.size
                    && payload.mtime_ms == arrival.seen.mtime_ms
            });
            if payload.is_none() {
                group.stale = true;
                let detail = r#"{"reason":"the file changed while it was scanned"}"#;
                failed.push((arrival.seen.path.clone(), "skipped", detail.to_owned()));
            }
            arrival.payload = payload;
        }
    }
    Some(batch)
}

impl ScanRun {
    /// Takes up a claimed scan job, from the start or from where an
    /// earlier run of it stopped.
    pub fn open(
        job: Job,
        server: &ServerStore,
        library: &Catalog,
        settings: ScanSettings,
    ) -> Result<Self, Error> {
        let source = job
            .target
            .map(|target| library.source(target))
            .transpose()?
            .flatten()
            .ok_or(Error::NoSuchSource)?;
        let root = server
            .roots()?
            .into_iter()
            .find(|(name, _)| *name == source.name)
            .map(|(_, path)| PathBuf::from(path))
            .ok_or_else(|| Error::NoRootPath {
                name: source.name.clone(),
            })?;
        let checkpoint: Checkpoint = job
            .checkpoint_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        // A step that committed and whose checkpoint was never saved is
        // found by its command ID, and is not done again. What it counted
        // is in what it stored.
        let (mut step, mut summary, mut dirty, mut matching) = (
            job.step,
            checkpoint.summary,
            checkpoint.dirty || server.was_last_scan_cut_off()?,
            checkpoint.matching,
        );
        while let Some(result) = library.command_result(step_command(job.public_id, step + 1))? {
            step += 1;
            dirty = true;
            matching = false;
            if let Ok(delta) = serde_json::from_str::<StepDelta>(&result) {
                summary = combine(summary, delta.counts, u64::saturating_add);
                dirty = delta.dirty;
            } else if let Ok(resolved) = serde_json::from_str::<Resolved>(&result) {
                summary.assignments += resolved.assignments;
                summary.recordings += resolved.recordings;
                summary.releases += resolved.releases;
            }
        }
        // Everything that needs the root is done before the resolver's step.
        // Once the resolver's step has committed, nothing is walked again: a
        // root that is offline now does not fail a scan that was done.
        let last = match step {
            0 => None,
            _ => library.command_result(step_command(job.public_id, step))?,
        };
        let resolved = last
            .as_deref()
            .is_some_and(|result| serde_json::from_str::<Resolved>(result).is_ok());
        if resolved {
            dirty = false;
        }
        let first = server.is_first_scan_running()?.then(FirstScan::default);
        Ok(Self {
            job,
            source,
            root,
            settings,
            // A scan whose resolve committed (or whose changes were already
            // projected before `Phase::Resolve`) may have stopped before it
            // judged the tracks; resume directly in `Phase::Match` without
            // walking the root again.
            phase: if resolved || matching {
                Phase::Match
            } else {
                Phase::Walk
            },
            step,
            summary,
            dirty,
            walked: None,
            known: HashMap::new(),
            gone_by_audio: HashMap::new(),
            gone: Vec::new(),
            queue: Vec::new(),
            cursor: 0,
            batch: Vec::new(),
            clock: Arc::clone(library.clock()),
            first,
            cover_queue: Vec::new(),
            cover_cursor: 0,
            cover_batch: Vec::new(),
            images: Arc::default(),
            inherited: HashMap::new(),
            replaced: Vec::new(),
            arrived: Vec::new(),
            staged: 0,
            settled: false,
            moves: VecDeque::new(),
            judged: VecDeque::new(),
            recording: 0,
            verdicts: checkpoint.verdicts,
            known_sidecars: HashMap::new(),
            sidecar_queue: Vec::new(),
            sidecar_ops: Vec::new(),
            picture_colors: ScanColors::new(),
            failed: Vec::new(),
            label: None,
            cancel: None,
        })
    }

    /// Guards every library transaction this scan begins with `cancel`.
    pub fn with_cancel(mut self, cancel: crate::JobCancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// The job this run is of.
    pub fn job(&self) -> &Job {
        &self.job
    }

    #[cfg(feature = "test-helpers")]
    pub fn in_match_phase(&self) -> bool {
        self.phase == Phase::Match
    }

    /// The half of a step that touches files and no database: the walk, or
    /// reading the next batch. It returns `false` if it was asked to stop
    /// part-way; nothing is kept of a step that stopped, and the caller
    /// does not commit it.
    ///
    /// `tick` is called after every file read, with the job's progress as
    /// it then is. The caller decides how often to save it: about once a
    /// second.
    pub fn prepare(
        &mut self,
        stop: &AtomicBool,
        tick: &mut dyn FnMut(Progress),
    ) -> Result<bool, Error> {
        match self.phase {
            Phase::Walk => {
                self.label = Some(format!("walking {}", self.source.name));
                self.walked = Some(walk(&self.root, stop)?);
            }
            Phase::Read => {
                if let Some(first) = &mut self.first {
                    first.began_ms.get_or_insert(self.clock.now_ms());
                }
                let end = self.batch_end();
                let folders = unseen_folders(
                    self.queue.get(self.cursor..end).unwrap_or(&[]),
                    &self.images,
                );
                if !folders.is_empty() && !self.ensure_folder_images(&folders, stop) {
                    return Ok(false);
                }
                let files = self.queue.get(self.cursor..end).unwrap_or(&[]);
                self.label = files.first().map(|file| file.path.clone());
                let mut progress = self.progress();
                let mut read = |payload: &Payload| {
                    progress.done += 1;
                    progress.bytes += i64::try_from(payload.size).unwrap_or(0);
                    progress.label = Some(payload.path.clone());
                    tick(progress.clone());
                };
                let ctx = ReadBatchCtx {
                    root: &self.root,
                    images: &self.images,
                    known: &self.known,
                    picture_colors: &self.picture_colors,
                };
                let batch = read_batch(&ctx, files, self.settings.threads, stop, &mut read);
                let Some(batch) = batch else {
                    return Ok(false);
                };
                self.batch = batch;
            }
            Phase::Covers => {
                let end = (self.cover_cursor + self.settings.batch_files.max(1))
                    .min(self.cover_queue.len());
                let folders = unseen_folders(
                    self.cover_queue.get(self.cover_cursor..end).unwrap_or(&[]),
                    &self.images,
                );
                if !folders.is_empty() && !self.ensure_folder_images(&folders, stop) {
                    return Ok(false);
                }
                let files = self.cover_queue.get(self.cover_cursor..end).unwrap_or(&[]);
                self.label = files.first().map(|file| file.path.clone());
                let mut progress = self.progress();
                let mut batch = Vec::with_capacity(files.len());
                for file in files {
                    let Some(known) = self.known.get(&file.path) else {
                        continue;
                    };
                    let (folder_images, version) = self.images.resolve(&file.path, Some(known));
                    let upgraded = !known.unchecked_folder.is_empty() && version == PAYLOAD_VERSION;
                    if upgraded || folder_images != known.folder_images {
                        batch.push(RecordOp::UpdateFolderImages {
                            item: known.id,
                            folder_images,
                            version,
                        });
                        progress.done += 1;
                    } else {
                        progress.skipped += 1;
                    }
                    progress.label = Some(file.path.clone());
                    tick(progress.clone());
                }
                self.cover_batch = batch;
            }
            Phase::Moves | Phase::Replaced => {
                if !std::mem::replace(&mut self.settled, true) {
                    self.settle();
                }
                let groups = match self.phase {
                    Phase::Moves => &mut self.moves,
                    _ => &mut self.judged,
                };
                let ctx = ReadBatchCtx {
                    root: &self.root,
                    images: &self.images,
                    known: &self.known,
                    picture_colors: &self.picture_colors,
                };
                let Some(batch) = fill(&ctx, groups, self.settings, stop, &mut self.failed) else {
                    return Ok(false);
                };
                self.recording = batch;
            }
            Phase::Sidecars => self.read_sidecars(stop),
            _ => {}
        }
        // Early exit before taking the library lock or judging replacements:
        // what a batch read, and which files the walk found gone or other
        // audio at, are of the folder that was walked. A root that is no
        // longer that folder, as when its disk went away or another was
        // mounted at its path, ends the scan: nothing more is recorded, and
        // nothing is taken for gone or replaced. `commit` verifies again
        // immediately before every write derived from the root.
        let judged = matches!(
            self.phase,
            Phase::Read
                | Phase::Covers
                | Phase::Moves
                | Phase::Missing
                | Phase::Replaced
                | Phase::Sidecars
        );
        if judged {
            self.verify_root()?;
        }
        Ok(!stop.load(Ordering::Relaxed))
    }

    /// Reads and caches walked folder images for `folders`, using bounded
    /// concurrency and shared colour deduplication. Returns `false` if the scan
    /// was asked to stop before finishing.
    fn ensure_folder_images(&mut self, folders: &[String], stop: &AtomicBool) -> bool {
        let Some(walked) = &self.walked else {
            return false;
        };
        let candidates = |folder: &str| walked.images.get(folder).map_or(&[][..], Vec::as_slice);
        let mut pending = HashSet::new();
        let mut jobs = Vec::new();
        for folder in folders {
            for image in candidates(folder) {
                if image.name.starts_with("../")
                    && (self.inherited.contains_key(&image.file.path)
                        || !pending.insert(&image.file.path))
                {
                    continue;
                }
                jobs.push((folder, image, FolderImageRead::Absent));
            }
        }
        // Write each result into its own slot, preserving candidate order.
        let workers = self.settings.threads.clamp(1, MAX_SCAN_COLOR_DECODES);
        let chunk_size = jobs.len().div_ceil(workers).max(1);
        let read = |chunk: &mut [(&String, &crate::local_art::Candidate, FolderImageRead)]| {
            for (_, image, outcome) in chunk {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                *outcome = read_folder_image_with_color(&self.root, image, &self.picture_colors);
            }
        };
        std::thread::scope(|scope| {
            let mut chunks = jobs.chunks_mut(chunk_size);
            if let Some(first) = chunks.next() {
                for chunk in chunks {
                    scope.spawn(move || read(chunk));
                }
                read(first);
            }
        });
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let images = &mut Arc::make_mut(&mut self.images).by_folder;
        for (folder, image, outcome) in jobs {
            if let FolderImageRead::Unavailable { message, .. } = &outcome {
                let error = ritornel_domain::payload::ReadError {
                    kind: UNAVAILABLE.to_owned(),
                    message: message.clone(),
                };
                if let Ok(detail) = serde_json::to_string(&error) {
                    self.failed
                        .push((image.file.path.clone(), "skipped", detail));
                }
            }
            if image.name.starts_with("../") {
                self.inherited.insert(image.file.path.clone(), outcome);
            } else {
                images.entry(folder.clone()).or_default().push(outcome);
            }
        }
        for folder in folders {
            let reads = images.entry(folder.clone()).or_default();
            // Inherited candidates always follow all local candidates.
            for image in candidates(folder)
                .iter()
                .filter(|c| c.name.starts_with("../"))
            {
                if let Some(read) = self.inherited.get(&image.file.path) {
                    reads.push(read.clone());
                }
            }
        }
        true
    }

    /// For a confirmed move within the same folder, re-resolves `folder_images`
    /// against the moving item's prior artwork so a file rename during an
    /// unreadable cover keeps its folder's cover without leaking artwork across
    /// different folders.
    fn preserve_moved_folder_images(&self, ops: &mut [RecordOp]) {
        if !ops.iter().any(|op| matches!(op, RecordOp::Move { .. })) {
            return;
        }
        let by_id: HashMap<i64, (&str, &Known)> = self
            .known
            .iter()
            .map(|(path, known)| (known.id, (path.as_str(), known)))
            .collect();
        for op in ops {
            let RecordOp::Move { item, payload } = op else {
                continue;
            };
            let Some(&(old_path, prior)) = by_id.get(item) else {
                continue;
            };
            let folder = folder_of(&payload.path);
            if folder_of(old_path) == folder {
                self.images.apply(payload, Some(prior));
            }
        }
    }

    /// Checks that the root is still the folder the walk saw. Every walk has
    /// the root's identity: one the system would not give was refused, since
    /// two unknown identities prove nothing.
    fn verify_root(&self) -> Result<(), Error> {
        let walked_id = self.walked.as_ref().map(|walked| walked.root_id);
        if walked_id.is_none() || folder_id(&self.root) != walked_id {
            return Err(Error::RootOffline {
                path: self.root.clone(),
            });
        }
        Ok(())
    }

    /// How many more files a first scan is to read before it shows them, about.
    /// No other scan ever does.
    fn due(&self) -> Option<usize> {
        let first = self.first.as_ref()?;
        let Some((at, rest)) = first.shown else {
            return Some(self.settings.show_files.saturating_sub(self.cursor));
        };
        let now = self.clock.now_ms();
        // A clock that was set back ends the rest.
        let left = if now < at {
            0
        } else {
            rest.saturating_sub(now - at).max(0)
        };
        let read = now.saturating_sub(first.began_ms.unwrap_or(at)).max(1);
        let files = left as f64 * self.cursor as f64 / read as f64;
        Some(files.ceil() as usize)
    }

    /// Where the batch to read now ends in the queue. In a first scan that is
    /// between two albums, unless one alone is larger than a batch, so that no
    /// album is recorded in part when it is cut off or somebody corrects one.
    fn batch_end(&self) -> usize {
        let end = (self.cursor + self.settings.batch_files.max(1)).min(self.queue.len());
        let Some(due) = self.due() else { return end };
        let mut borders = (self.cursor + 1..=end).filter(|at| self.is_between_albums(*at));
        let shown = borders.clone().find(|at| at - self.cursor >= due);
        shown.or_else(|| borders.next_back()).unwrap_or(end)
    }

    /// Whether the files of the queue before `at` and from it on are of
    /// different albums.
    fn is_between_albums(&self, at: usize) -> bool {
        let album = |at: usize| self.queue.get(at).map(|file| album_folder(&file.path));
        at.checked_sub(1).and_then(album) != album(at)
    }

    /// Shows the albums that a first scan has recorded. The end shows it all again.
    fn show(&mut self, library: &Catalog) -> Result<(), Error> {
        let is_due = self.due() == Some(0) && self.cursor < self.queue.len();
        if !is_due || !self.is_between_albums(self.cursor) {
            return Ok(());
        }
        let began = self.clock.now_ms();
        if library.is_chosen_by_id()? {
            self.rest(i64::MAX);
            return Ok(());
        }
        let shown = library.resolve_with(PROJECT_REQUEST, self.cancel.clone());
        // What is shown has the plays that were imported of it.
        let matched = shown.and_then(|shown| {
            (library.match_imports)(library, self.cancel.clone())?;
            Ok(shown)
        });
        match matched {
            Ok(done) => self.count(done.map(|(_, done)| done).unwrap_or_default()),
            Err(error) => {
                tracing::warn!(%error, "the albums read so far are not shown yet");
            }
        }
        // One that fails at once rests as well.
        let took = self
            .clock
            .now_ms()
            .saturating_sub(began)
            .max(LEAST_SHOWING_MS);
        self.rest(took.saturating_mul(self.settings.show_rest.into()));
        Ok(())
    }

    /// Notes that albums were shown now, and for how many milliseconds to rest.
    fn rest(&mut self, rest: i64) {
        if let Some(first) = &mut self.first {
            first.shown = Some((self.clock.now_ms(), rest));
        }
    }

    /// Adds what a resolve wrote to the summary.
    fn count(&mut self, resolved: Resolved) {
        self.summary.assignments += resolved.assignments;
        self.summary.recordings += resolved.recordings;
        self.summary.releases += resolved.releases;
    }

    /// The request of the job's next library write: its next step.
    fn next_step(&mut self) -> WriteRequest {
        self.next_step_as("scan.step")
    }

    /// The request of the job's next library write, as `method`.
    fn next_step_as(&mut self, method: &'static str) -> WriteRequest {
        self.step += 1;
        WriteRequest {
            method,
            command: Some(Command {
                id: step_command(self.job.public_id, self.step),
                fingerprint: Fingerprint::of(method, &self.step.to_be_bytes()),
            }),
            client: None,
        }
    }

    /// What follows every library commit of the job that the resolver
    /// must see.
    fn committed(&mut self) -> Result<(), Error> {
        self.dirty = true;
        self.fail_point()
    }

    /// The fail point, after any library commit of the job.
    fn fail_point(&self) -> Result<(), Error> {
        if self.settings.fail_after_step == Some(self.step) {
            return Err(Error::FailPoint);
        }
        Ok(())
    }

    /// The half of a step that touches the databases and no file. It
    /// returns the summary once the scan is finished.
    pub fn commit(&mut self, library: &Catalog) -> Result<Option<ScanSummary>, Error> {
        let before = self.summary;
        match self.phase {
            Phase::Walk => self.sort_walk(library)?,
            Phase::Read => {
                self.record(library)?;
                self.show(library)?;
            }
            Phase::Covers => self.record_covers(library)?,
            Phase::Moves => {
                let mut ops = Vec::new();
                for group in self.moves.drain(..self.recording) {
                    if !group.stale {
                        ops.extend(group.record(&mut self.summary).0);
                    }
                }
                if self.moves.is_empty() {
                    self.phase = Phase::Missing;
                }
                if !ops.is_empty() {
                    self.preserve_moved_folder_images(&mut ops);
                    self.verify_root()?;
                    let request = self.next_step();
                    let receipt = stored(before, self.summary, true)?;
                    let pictures = pictures_for(self, &ops);
                    library.record_with(
                        request,
                        self.source.row,
                        ops,
                        pictures,
                        receipt,
                        self.cancel.clone(),
                    )?;
                    self.committed()?;
                }
            }
            Phase::Missing => {
                // What the walk did not find and no file moved from. The
                // root was reachable, or the walk would have failed.
                // A job that started again adds to what it marked before,
                // which its walk now finds missing already.
                let gone: Vec<i64> = std::mem::take(&mut self.gone);
                self.summary.missing += gone.len() as u64;
                self.phase = Phase::Replaced;
                if !gone.is_empty() {
                    self.verify_root()?;
                    let request = self.next_step();
                    let receipt = stored(before, self.summary, true)?;
                    library.mark_missing(request, gone, receipt, self.cancel.clone())?;
                    self.committed()?;
                }
            }
            Phase::Replaced => self.record_replaced(library)?,
            Phase::Sidecars => {
                if self.sidecar_queue.is_empty() {
                    self.phase = Phase::Resolve;
                }
                let ops = std::mem::take(&mut self.sidecar_ops);
                if !ops.is_empty() {
                    self.verify_root()?;
                    let request = self.next_step_as(SIDECARS_METHOD);
                    let receipt = stored(before, self.summary, self.dirty)?;
                    library.record_sidecars(
                        request,
                        self.source.row,
                        ops,
                        receipt,
                        self.cancel.clone(),
                    )?;
                    self.fail_point()?;
                }
            }
            Phase::Resolve => {
                let stale = !self.dirty && library.needs_resolving()?;
                if stale && library.catalog_is_current()? {
                    tracing::warn!("a scan found stale files that a start would have missed");
                    library.resolver.unload();
                }
                if self.dirty || stale {
                    self.label = Some("resolving".to_owned());
                    let request = self.next_step();
                    match library.resolve_with(request, self.cancel.clone())? {
                        Some((_, resolved)) => {
                            self.count(resolved);
                            self.dirty = false;
                            self.fail_point()?;
                            // What the library holds changed: the tracks other
                            // services named are judged again next, so that
                            // a record bought has its plays at once.
                            self.phase = Phase::Match;
                        }
                        // Nothing was written by explicit resolve (for example,
                        // background projection or startup catch-up already
                        // projected this scan's committed batches). Still run
                        // the matcher whenever this scan committed file changes,
                        // keeping `dirty` set until `Phase::Match` finishes so a
                        // restart before matching cannot skip it.
                        None => {
                            self.step -= 1;
                            self.label = None;
                            if self.dirty {
                                self.phase = Phase::Match;
                            } else {
                                self.phase = Phase::Done;
                                return Ok(Some(self.summary));
                            }
                        }
                    }
                } else {
                    self.phase = Phase::Done;
                    self.label = None;
                    return Ok(Some(self.summary));
                }
                self.label = None;
            }
            Phase::Match => {
                // A write of its own, which writes nothing when no binding
                // moves, and so is safe to repeat.
                (library.match_imports)(library, self.cancel.clone())?;
                self.dirty = false;
                self.phase = Phase::Done;
                self.label = None;
                return Ok(Some(self.summary));
            }
            Phase::Done => return Ok(Some(self.summary)),
        }
        Ok(None)
    }

    /// Compares the walk with what the library holds: which files to read,
    /// and which items' files are gone.
    fn sort_walk(&mut self, library: &Catalog) -> Result<(), Error> {
        let Some(walked) = &self.walked else {
            return Err(Error::Corrupt("a scan with no walk"));
        };
        let colored = library.colored_image_hashes()?;
        self.known = library.known_items(self.source.row, &colored)?;
        self.picture_colors.seed_known(colored);
        Arc::make_mut(&mut self.images)
            .unreadable
            .clone_from(&walked.unreadable);
        let mut present: HashSet<&str> = HashSet::with_capacity(walked.files.len());
        let mut unchanged = 0;
        for file in &walked.files {
            present.insert(file.path.as_str());
            let walked_images = walked
                .images
                .get(folder_of(&file.path))
                .map_or(&[][..], Vec::as_slice);
            // A known path with the same size and time is skipped when its
            // folder's images match; when only the folder's images differ,
            // check and update the cover without re-reading the audio.
            match self.known.get(&file.path) {
                Some(known)
                    if !known.missing
                        && !known.io_failed
                        && !known.check_embedded
                        && unsigned(known.size) == file.size
                        && known.mtime_ms == file.mtime_ms =>
                {
                    if known.unchecked_folder.is_empty()
                        && matches_folder_images(&known.folder_images, walked_images)
                    {
                        unchanged += 1;
                    } else {
                        self.cover_queue.push(file.clone());
                    }
                }
                _ => self.queue.push(file.clone()),
            }
        }
        // A file in a folder the walk could not read is neither there nor
        // gone: it is left as it was.
        let unread = |path: &str| {
            walked.unreadable.iter().any(|folder| {
                path.strip_prefix(folder.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        for (path, known) in &self.known {
            if present.contains(path.as_str()) || unread(path) {
                continue;
            }
            if let Some(audio) = &known.audio {
                self.gone_by_audio
                    .entry(audio.clone())
                    .or_default()
                    .push(known.id);
            }
            if !known.missing {
                self.gone.push(known.id);
            }
        }
        self.gone.sort_unstable();
        // Known paths are read first, so that by the time a new path is
        // placed, every item whose path now holds other audio is known. A first scan
        // reads each album's files together, before those of the folders in it. The
        // slash keeps folders side by side in the order of their paths.
        let (known, is_first) = (&self.known, self.first.is_some());
        self.queue.sort_by_cached_key(|file| {
            let album = is_first.then(|| format!("{}/", album_folder(&file.path)));
            (!known.contains_key(&file.path), album)
        });
        for (path, why) in &walked.skipped {
            self.failed
                .push((path.clone(), "skipped", format!("{{\"reason\":\"{why}\"}}")));
        }
        self.sort_sidecars(library)?;
        let Some(walked) = &self.walked else {
            return Err(Error::Corrupt("a scan with no walk"));
        };
        self.summary.files = walked.files.len() as u64;
        self.summary.unchanged = unchanged;
        self.phase = if !self.queue.is_empty() {
            Phase::Read
        } else if !self.cover_queue.is_empty() {
            Phase::Covers
        } else {
            Phase::Moves
        };
        Ok(())
    }

    /// Records the batch that was read, in one library transaction.
    fn record(&mut self, library: &Catalog) -> Result<(), Error> {
        // What was read. Where a batch is to end goes by the time, and may be elsewhere now.
        let end = self.cursor + self.batch.len();
        let batch = std::mem::take(&mut self.batch);
        let mut ops = Vec::with_capacity(batch.len());
        let mut counted = self.summary;
        for payload in batch {
            if let Some(error) = payload
                .error
                .as_ref()
                .filter(|error| error.kind == UNAVAILABLE)
            {
                // Nothing is recorded: the file keeps what was last read of
                // it, and its size and time, so the next scan reads it.
                let detail = serde_json::to_string(error)?;
                self.failed.push((payload.path.clone(), "skipped", detail));
                continue;
            }
            let audio = payload.audio.as_ref().map(|audio| audio.hash.clone());
            // Read again only because its last read failed on I/O, and it
            // still cannot be read: there is nothing new to record.
            let still = self.known.get(&payload.path).is_some_and(|known| {
                known.io_failed
                    && !known.missing
                    && audio.is_none()
                    && unsigned(known.size) == payload.size
                    && known.mtime_ms == payload.mtime_ms
            });
            if still {
                counted.unchanged += 1;
                continue;
            }
            counted.bytes_read += payload.size;
            if audio.is_none() {
                counted.unreadable += 1;
                let detail = payload
                    .error
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;
                self.failed
                    .push((payload.path.clone(), "failed", detail.unwrap_or_default()));
            }
            // The item's own file: the same audio under other tags, a file
            // that is back, or one that cannot be read now. After a failed
            // read, it is the only audio the item has had. An item that has
            // had none is judged, as another item's file may have moved
            // onto its path.
            let own = |known: &Known| match (&known.audio, &audio) {
                (_, None) => true,
                (Some(had), Some(now)) => had == now,
                (None, Some(now)) => {
                    !known.earlier_audio.is_empty()
                        && known.earlier_audio.iter().all(|had| had == now)
                }
            };
            match self.known.get(&payload.path) {
                Some(known) if own(known) => {
                    if known.missing {
                        counted.returned += 1;
                    } else {
                        counted.changed += 1;
                    }
                    ops.push(RecordOp::Update {
                        item: known.id,
                        payload,
                    });
                }
                // Other audio at a known path. Whether it is the same song
                // is the resolver's to say, once everything is recorded,
                // unless the item's own file turns up at a new path.
                Some(known) => {
                    if let Some(audio) = &known.audio {
                        self.gone_by_audio
                            .entry(audio.clone())
                            .or_default()
                            .push(known.id);
                    }
                    self.replaced.push((known.id, payload));
                }
                None => self.place(payload, &mut counted, &mut ops),
            }
        }
        self.cursor = end;
        if self.cursor >= self.queue.len() {
            self.phase = if !self.cover_queue.is_empty() {
                Phase::Covers
            } else {
                Phase::Moves
            };
        }
        // A batch with nothing to write still counts the files it found
        // unchanged.
        if ops.is_empty() {
            self.summary = counted;
            return Ok(());
        }
        self.verify_root()?;
        let request = self.next_step();
        let receipt = stored(self.summary, counted, true)?;
        let pictures = pictures_for(self, &ops);
        library.record_with(
            request,
            self.source.row,
            ops,
            pictures,
            receipt,
            self.cancel.clone(),
        )?;
        self.summary = counted;
        self.committed()
    }

    /// Records folder-image updates for unchanged audio files without rehashing
    /// their audio. When the resolved folder images match what is already
    /// stored (for example an unreadable replacement keeping prior artwork, or
    /// an unreadable new cover with none), nothing is written and no revision
    /// is taken.
    fn record_covers(&mut self, library: &Catalog) -> Result<(), Error> {
        let ops = std::mem::take(&mut self.cover_batch);
        let end =
            (self.cover_cursor + self.settings.batch_files.max(1)).min(self.cover_queue.len());
        let mut counted = self.summary;
        counted.changed += ops.len() as u64;
        counted.unchanged += (end - self.cover_cursor - ops.len()) as u64;
        self.cover_cursor = end;
        if self.cover_cursor >= self.cover_queue.len() {
            self.phase = Phase::Moves;
        }
        if ops.is_empty() {
            self.summary = counted;
            return Ok(());
        }
        self.verify_root()?;
        let request = self.next_step();
        let receipt = stored(self.summary, counted, true)?;
        let pictures = pictures_for(self, &ops);
        library.record_with(
            request,
            self.source.row,
            ops,
            pictures,
            receipt,
            self.cancel.clone(),
        )?;
        self.summary = counted;
        self.committed()
    }

    /// Places a file at a path the library has no live item at. One with
    /// the audio of an item whose path is gone, or now holds other audio,
    /// may be that item's file, moved: it waits until every file is read
    /// ([`settle`](Self::settle)), since only then is it known whether it is
    /// the one file with that audio. Any other is a new item.
    fn place(&mut self, payload: Payload, counted: &mut ScanSummary, ops: &mut Vec<RecordOp>) {
        let audio = audio_of(&payload)
            .filter(|audio| self.gone_by_audio.contains_key(*audio))
            .map(str::to_owned);
        let Some(audio) = audio else {
            counted.new += 1;
            ops.push(RecordOp::New(payload));
            return;
        };
        let weight = weight(&payload);
        let seen = Seen {
            path: payload.path.clone(),
            size: payload.size,
            mtime_ms: payload.mtime_ms,
        };
        let held = self.staged + weight <= self.settings.staged_bytes;
        if held {
            self.staged += weight;
        }
        self.arrived.push(Arrival {
            seen,
            audio,
            payload: held.then_some(payload),
        });
    }

    /// Settles, once every file has been read, the files that may hold a
    /// gone item's audio: those at new paths with it, and those at known
    /// paths that now hold other audio. An item whose path is gone, or holds
    /// other audio, moved to a file only where that file is the one such
    /// file with its audio, and no other gone item has it too. Where two
    /// files have it, a copy as much as a move, neither takes the item's
    /// corrections and listening history: one at a new path is new, one at a
    /// known path is judged as replaced audio, and the item is left as it
    /// was found, missing if its path is gone. Files that swapped paths, or
    /// moved round a ring, each take another's place, and an item another's
    /// file moved onto, whose own file this scan found nowhere, is retired
    /// with everything it has, as when a different song takes a path. A file
    /// at a path whose item moved away is a new item.
    ///
    /// What becomes of a file depends on the others with its audio, and, at
    /// a known path, on those with the audio of the item there. Files so
    /// linked are one [`Group`].
    fn settle(&mut self) {
        let replaced = std::mem::take(&mut self.replaced);
        let arrived = std::mem::take(&mut self.arrived);
        let (mut linked, mut holders) = (Linked::default(), HashMap::<String, usize>::new());
        // Audio that cannot be read is never held as replaced.
        let audio = |payload: &Payload| audio_of(payload).unwrap_or_default().to_owned();
        for (_, payload) in &replaced {
            let hash = audio(payload);
            if let Some(had) = self
                .known
                .get(&payload.path)
                .and_then(|known| known.audio.as_ref())
            {
                linked.link(&hash, had);
            }
            *holders.entry(hash).or_default() += 1;
        }
        for arrival in &arrived {
            *holders.entry(arrival.audio.clone()).or_default() += 1;
        }
        let moved_to = |hash: &str| -> Option<i64> {
            match self.gone_by_audio.get(hash)?.as_slice() {
                [item] if holders.get(hash) == Some(&1) => Some(*item),
                _ => None,
            }
        };
        let (mut groups, mut at) = (Vec::<Group>::new(), HashMap::<usize, usize>::new());
        let mut group = |groups: &mut Vec<Group>, hash: &str| -> usize {
            *at.entry(linked.set(hash)).or_insert_with(|| {
                groups.push(Group::default());
                groups.len() - 1
            })
        };
        for arrival in arrived {
            let (item, index) = (moved_to(&arrival.audio), group(&mut groups, &arrival.audio));
            if let Some(group) = groups.get_mut(index) {
                group.arrived.push((arrival, item));
            }
        }
        for (here, payload) in replaced {
            let hash = audio(&payload);
            let (item, index) = (moved_to(&hash), group(&mut groups, &hash));
            if let Some(group) = groups.get_mut(index) {
                group.replaced.push((here, payload, item));
            }
        }
        let moved: HashSet<i64> = groups.iter().flat_map(Group::moved).collect();
        self.gone.retain(|gone| !moved.contains(gone));
        for group in groups {
            if group.left().next().is_some() {
                self.judged.push_back(group);
            } else {
                self.moves.push_back(group);
            }
        }
    }

    /// Settles the files whose audio changed at a path the library knew.
    /// The new audio is resolved as if it were a new file: if it lands on
    /// the recording the item has, the item is kept, and if not, the item
    /// is retired and a new one takes the path. The rest of each one's group
    /// is recorded with it: were a copy beside it recorded first, a scan
    /// cut off between the two would find it the only file with its audio.
    ///
    /// The files are judged together, before the first batch of groups is
    /// recorded, and the job checkpoints the verdicts before the first group is written.
    fn record_replaced(&mut self, library: &Catalog) -> Result<(), Error> {
        // Save newly judged files in the job checkpoint before recording a batch.
        if self.judge(library)? {
            self.verify_root()?;
            return Ok(());
        }
        let before = self.summary;
        let mut ops = Vec::new();
        for group in self.judged.drain(..self.recording) {
            let verdicts: HashMap<i64, bool> = (group.replaced.iter())
                .filter_map(|(here, ..)| Some((*here, self.verdicts.remove(here)?.kept)))
                .collect();
            if group.stale {
                continue;
            }
            let (with, left) = group.record(&mut self.summary);
            ops.extend(with);
            for (item, payload) in left {
                match verdicts.get(&item) {
                    Some(true) => {
                        self.summary.changed += 1;
                        ops.push(RecordOp::Update { item, payload });
                    }
                    Some(false) => {
                        self.summary.retired += 1;
                        ops.push(RecordOp::Retire { item, payload });
                    }
                    None => return Err(Error::Corrupt("a replaced file that was not judged")),
                }
            }
        }
        if self.judged.is_empty() {
            self.verdicts.clear();
            self.phase = Phase::Sidecars;
            self.label = Some("reading rip logs and CUE sheets".to_owned());
        }
        if ops.is_empty() {
            return Ok(());
        }
        self.preserve_moved_folder_images(&mut ops);
        self.verify_root()?;
        let request = self.next_step();
        let receipt = stored(before, self.summary, true)?;
        let pictures = pictures_for(self, &ops);
        library.record_with(
            request,
            self.source.row,
            ops,
            pictures,
            receipt,
            self.cancel.clone(),
        )?;
        self.committed()
    }

    /// Judges the replaced files that have no verdict, or one on another
    /// file.
    fn judge(&mut self, library: &Catalog) -> Result<bool, Error> {
        let unjudged: Vec<(i64, &Payload)> = (self.judged.iter())
            .flat_map(Group::left)
            .filter(|(item, payload)| {
                let judged = self.verdicts.get(item);
                judged.is_none_or(|judged| *judged != Verdict::of(payload, judged.kept))
            })
            .collect();
        if unjudged.is_empty() {
            return Ok(false);
        }
        let (model, _) = library.load()?;
        let index: HashMap<i64, usize> = (model.items.iter().enumerate())
            .map(|(index, item)| (item.id.raw(), index))
            .collect();
        let mut replacements = Vec::with_capacity(unjudged.len());
        for (item, payload) in &unjudged {
            let Some(index) = index.get(item).copied() else {
                return Err(Error::Corrupt("a scan of an item that is gone"));
            };
            let audio = match &payload.audio {
                Some(audio) => library.asset_of(audio.hash_scheme, &audio.hash)?,
                None => None,
            };
            replacements.push(Replacement {
                index,
                audio: audio.map(ritornel_domain::AudioAssetKey::from_raw),
                facts: Facts::from_claims(&extract(payload)),
            });
        }
        let kept = judge_replacements(&model, &replacements, &Policy::current());
        let verdicts: Vec<(i64, Verdict)> = (unjudged.into_iter().zip(kept))
            .map(|((item, payload), kept)| (item, Verdict::of(payload, kept)))
            .collect();
        self.verdicts.extend(verdicts);
        Ok(true)
    }

    /// Compares the sidecars the walk found near the audio with those the
    /// library has: which to read, and which are gone. A sidecar counts
    /// in a folder of audio, in a folder inside one, or in the folder
    /// above one.
    fn sort_sidecars(&mut self, library: &Catalog) -> Result<(), Error> {
        let Some(walked) = &self.walked else {
            return Err(Error::Corrupt("a scan with no walk"));
        };
        self.known_sidecars = library.known_sidecars(self.source.row)?;
        let unread = |path: &str| {
            walked.unreadable.iter().any(|folder| {
                path.strip_prefix(folder.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        // The folders of audio: those the walk found, and those of known
        // files in folders it could not read, which are left as they were.
        let audio: HashSet<&str> = walked
            .files
            .iter()
            .map(|file| file.path.as_str())
            .chain(
                self.known
                    .keys()
                    .map(String::as_str)
                    .filter(|path| unread(path)),
            )
            .map(folder_of)
            .collect();
        let above: HashSet<&str> = audio
            .iter()
            .filter(|folder| !folder.is_empty())
            .map(|folder| folder_of(folder))
            .collect();
        let near = |folder: &str| {
            audio.contains(folder)
                || above.contains(folder)
                || (!folder.is_empty() && audio.contains(folder_of(folder)))
        };
        let mut present: HashSet<&str> = HashSet::new();
        for seen in &walked.sidecars {
            if !near(folder_of(&seen.path)) {
                continue;
            }
            present.insert(seen.path.as_str());
            let same = self.known_sidecars.get(&seen.path).is_some_and(|known| {
                !known.missing
                    && unsigned(known.size) == seen.size
                    && known.mtime_ms == seen.mtime_ms
            });
            if !same {
                self.sidecar_queue.push(seen.clone());
            }
        }
        let mut gone: Vec<i64> = self
            .known_sidecars
            .iter()
            .filter(|(path, known)| {
                !known.missing && !present.contains(path.as_str()) && !unread(path)
            })
            .map(|(_, known)| known.id)
            .collect();
        gone.sort_unstable();
        self.sidecar_ops
            .extend(gone.into_iter().map(|id| SidecarOp::Gone { id }));
        Ok(())
    }

    /// Reads the next batch of the sidecar files that are new or changed:
    /// files whose sizes, as the walk found them, come to at most
    /// [`SIDECAR_BATCH_BYTES`], and of each file at most one byte more than
    /// a sidecar may be. Every file read counts, kept or not. A file that is
    /// no longer a sidecar, such as a text file that no longer reads as a
    /// rip log, is gone. A file that cannot be read now is left as it was.
    fn read_sidecars(&mut self, stop: &AtomicBool) {
        let mut bytes_read = 0;
        while bytes_read < SIDECAR_BATCH_BYTES && !stop.load(Ordering::Relaxed) {
            let Some(seen) = self.sidecar_queue.pop() else {
                break;
            };
            let size = usize::try_from(seen.size).unwrap_or(usize::MAX);
            if bytes_read > 0 && bytes_read.saturating_add(size) > SIDECAR_BATCH_BYTES {
                self.sidecar_queue.push(seen);
                break;
            }
            // A sidecar already marked gone is not marked again.
            let live = self
                .known_sidecars
                .get(&seen.path)
                .filter(|known| !known.missing)
                .map(|known| known.id);
            let name = seen.path.rsplit('/').next().unwrap_or(&seen.path);
            let read = read_under(&self.root, &seen.path, layout::SIDECAR_MAX_BYTES);
            if let Ok(bytes) = &read {
                bytes_read += bytes.len();
            }
            match read {
                Ok(bytes) if layout::keeps(name, &bytes) => {
                    self.sidecar_ops.push(SidecarOp::Read {
                        path: seen.path,
                        size: seen.size,
                        mtime_ms: seen.mtime_ms,
                        bytes,
                    });
                }
                Ok(_) => self
                    .sidecar_ops
                    .extend(live.map(|id| SidecarOp::Gone { id })),
                Err(error) if crate::platform::entry_missing(&error) => {
                    self.sidecar_ops
                        .extend(live.map(|id| SidecarOp::Gone { id }));
                }
                Err(_) => {}
            }
        }
    }

    /// Saves the scan's current progress and checkpoint to `server.db`.
    ///
    /// Committed step receipts remain in `library.db` so a crash between a
    /// step's commit and its checkpoint can replay the committed counts.
    /// Callers that allow online backups must hold the paired lock across
    /// [`Self::commit`], [`Self::take_items`], and this call so a backup
    /// never sees `server.db` (job creation, walk totals, failed-file rows,
    /// or replaced-file verdicts) behind `library.db`.
    pub fn save_progress(&mut self, server: &ServerStore) -> Result<Job, Error> {
        let saved = server.save_progress(self.job.id, self.progress())?;
        self.job.step = self.step;
        Ok(saved)
    }

    /// The job's counters and checkpoint as they now are, to be saved.
    pub fn progress(&self) -> Progress {
        let checkpoint = Checkpoint {
            summary: self.summary,
            dirty: self.dirty,
            matching: self.phase == Phase::Match,
            verdicts: self.verdicts.clone(),
        };
        let signed = |number: u64| i64::try_from(number).unwrap_or(i64::MAX);
        let read =
            self.summary.new + self.summary.changed + self.summary.moved + self.summary.returned;
        Progress {
            step: self.step,
            checkpoint_json: serde_json::to_string(&checkpoint).ok(),
            done: signed(read),
            // A job that started again counts what it read before, too.
            total: (self.phase != Phase::Walk).then(|| {
                signed(
                    self.summary
                        .files
                        .saturating_sub(self.summary.unchanged)
                        .max(read),
                )
            }),
            bytes: signed(self.summary.bytes_read),
            failed: signed(self.summary.unreadable),
            skipped: signed(self.summary.unchanged),
            label: self.label.clone(),
        }
    }

    /// The outcomes of single files since this was last asked: what could
    /// not be read, and what was passed over.
    pub fn take_items(&mut self) -> Vec<(String, &'static str, String)> {
        std::mem::take(&mut self.failed)
    }
}

fn stored(before: ScanSummary, after: ScanSummary, dirty: bool) -> Result<String, Error> {
    Ok(serde_json::to_string(&StepDelta {
        counts: combine(after, before, u64::saturating_sub),
        dirty,
    })?)
}

/// What a job's checkpoint says the scan has found so far.
pub fn scan_summary(job: &Job) -> Option<ScanSummary> {
    let checkpoint: Checkpoint = serde_json::from_str(job.checkpoint_json.as_deref()?).ok()?;
    Some(checkpoint.summary)
}

/// Runs a claimed scan job to its end in one go, saving its progress at
/// every step. A server's worker does the same a step at a time, so that
/// it can stop between steps.
pub fn run_scan(
    job: Job,
    server: &ServerStore,
    library: &Catalog,
    settings: ScanSettings,
) -> Result<ScanSummary, Error> {
    let stop = AtomicBool::new(false);
    let mut run = ScanRun::open(job, server, library, settings)?;
    loop {
        run.prepare(&stop, &mut |_| {})?;
        let finished = run.commit(library)?;
        server.add_job_items(run.job.id, run.take_items())?;
        run.save_progress(server)?;
        if let Some(summary) = finished {
            return Ok(summary);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_payload_holds_counts_every_string_of_its_tags() {
        let payload = |tag: Tag| Payload {
            tags: vec![tag],
            ..crate::media::read_file(Path::new("/nonexistent-root"), "a.flac", 1, 1, Vec::new())
        };
        let tag = |sub: usize, values: usize| Tag {
            key: "TXXX".to_owned(),
            block: None,
            sub: (sub > 0).then(|| "x".repeat(sub)),
            values: vec![String::new(); values],
            binary_len: None,
        };
        let plain = weight(&payload(tag(0, 0)));
        assert_eq!(weight(&payload(tag(1 << 20, 0))), plain + (1 << 20));
        let values = 1000 * size_of::<String>();
        assert_eq!(weight(&payload(tag(0, 1000))), plain + values);
    }

    #[test]
    fn rescan_does_not_redecode_already_colored_pictures() {
        use ritornel_store::{LibraryStore, NewJob, OsEntropy, SystemClock};
        use std::sync::Arc;

        let scratch = tempfile::tempdir().unwrap();
        let music = scratch.path().join("music");
        std::fs::create_dir_all(music.join("Alb")).unwrap();
        let flac = std::fs::read(crate::fixtures().join("a.flac")).unwrap();
        std::fs::write(music.join("Alb/01.flac"), &flac).unwrap();
        let cover_img = image::RgbImage::from_pixel(16, 16, image::Rgb([205, 40, 40]));
        let cover = crate::covers::scale(&image::DynamicImage::ImageRgb8(cover_img), 64).unwrap();
        std::fs::write(music.join("Alb/cover.jpg"), &cover).unwrap();

        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let server = ServerStore::open(
            &scratch.path().join("server.db"),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (store, _) = LibraryStore::create(
            &scratch.path().join("library.db"),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock,
            entropy,
        )
        .unwrap();
        server.claim_library(store.library_id()).unwrap();
        let artists = crate::artist_ids::ArtistReader {
            is_mbid: |_| false,
            is_placeholder: |_| false,
            read: |_| vec![],
            read_discogs: |_| None,
        };
        let library = Catalog::new(store, |_, _| Ok(0), |_, _| Ok(false), artists);
        library
            .add_source(
                WriteRequest {
                    method: "sources.add",
                    command: None,
                    client: None,
                },
                "music",
                |_, _| String::new(),
            )
            .unwrap();
        let source_id = library.sources().unwrap()[0].public_id;
        server.add_root("music", music.to_str().unwrap()).unwrap();

        let run_once = |cmd_byte: u8| -> usize {
            let (job, _) = server
                .start_job(
                    Command {
                        id: ritornel_store::Id::from_bytes([cmd_byte; 16]),
                        fingerprint: Fingerprint::of("scan", &[cmd_byte]),
                    },
                    "scan",
                    NewJob {
                        kind: "scan",
                        dedupe_key: "music".to_owned(),
                        target_kind: "source",
                        target: source_id,
                        params_json: "{}".to_owned(),
                        session: None,
                    },
                )
                .unwrap();
            let claimed = server
                .claim_job(ritornel_store::Id::from_bytes([cmd_byte + 10; 16]))
                .unwrap()
                .unwrap();
            assert_eq!(claimed.id, job.id);
            let stop = AtomicBool::new(false);
            let mut run =
                ScanRun::open(claimed, &server, &library, ScanSettings::default()).unwrap();
            loop {
                assert!(run.prepare(&stop, &mut |_| {}).unwrap());
                if run.commit(&library).unwrap().is_some() {
                    break;
                }
            }
            server
                .finish_job(job.id, ritornel_contract::JobState::Succeeded, None)
                .unwrap();
            run.picture_colors.decode_count()
        };

        // First scan decodes both the embedded picture and the folder cover.
        assert_eq!(run_once(1), 2);

        // Add a second track sharing the same embedded picture and folder cover
        // in a new folder with the same cover bytes: `seed_known` must skip
        // decoding both already-coloured pictures.
        std::fs::create_dir_all(music.join("Alb2")).unwrap();
        std::fs::write(music.join("Alb2/02.flac"), &flac).unwrap();
        std::fs::write(music.join("Alb2/cover.jpg"), &cover).unwrap();
        assert_eq!(run_once(2), 0);

        library.close().unwrap();
        server.close().unwrap();
    }
}
