//! What an album's release is identified by: what its files say, and the
//! discs that the rip logs and CUE sheets beside them describe. It only
//! reads. `identification_store.rs` stores what was decided by it. See
//! docs/internals/identification.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use ritornel_domain::identify::{Album, File, Identifier, are_copies};
use ritornel_domain::layout::Toc;
use ritornel_domain::library::Library;
use ritornel_domain::{Facts, SourceItemKey, file_numbers};
use ritornel_store::{cold, migrate, sqlite};
use rusqlite::{Connection, params_from_iter};
use serde::Serialize;

use crate::match_decisions::{ByHand, by_hand, by_hand_about};
use crate::one_release::library_of;
use crate::resolver_task::{InRamDisc, load_in, read_discs};
use crate::{Error, Id};

/// The scheme of the release IDs that files are tagged with.
const RELEASE: &str = "musicbrainz:release";

/// The first version of the policy whose decisions are stored with a hash of the
/// files' discs. What those before it settled still stands by the hash they had.
const DISCS_HASHED_SINCE: u32 = 8;

/// What one release of the library is identified by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    /// Performance credits from all copies.
    pub performers: Vec<String>,
    /// Composer tags distinguish writers from performers.
    pub composers: Vec<String>,
    /// What its files say, in playing order. Copies of one track that agree
    /// are one file here.
    pub album: Album,
    /// The identifiers that each of those files carries, or any copy of it.
    pub identifiers: Vec<Vec<Identifier>>,
    /// The discs that are known, in the order their files are played in.
    pub discs: Vec<Disc>,
    /// The releases and albums that a listener said some of the files are not
    /// of.
    pub refused: BTreeSet<Identifier>,
}

/// A hash of each of the two parts of the evidence. Evidence written in another
/// form counts as other evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EvidenceHashes {
    /// Of the identifiers and the discs, which are looked up, and of what was
    /// refused, which is passed over.
    pub identifying: [u8; 32],
    /// Of the names, titles, artists, lengths and discs, which are compared.
    pub describing: [u8; 32],
}

impl Evidence {
    /// Whether the files have each of their discs to the sector. One that lacks its
    /// gaps may be another disc, so what is found by it is only suggested.
    pub fn has_exact_discs(&self) -> bool {
        self.discs.iter().all(|disc| !disc.gapless)
    }

    /// The hashes that a decision is stored with, to tell what has changed
    /// since.
    pub fn hashes(&self) -> Result<EvidenceHashes, Error> {
        let on: Vec<Option<u32>> = self.album.files.iter().map(|file| file.disc).collect();
        let packaging: Vec<_> = self
            .discs
            .iter()
            .map(|disc| (disc.logged, &disc.barcodes))
            .collect();
        self.hashed_with(&(
            &self.album,
            on,
            &self.performers,
            &self.composers,
            packaging,
        ))
    }

    /// The hashes to compare those of a decision with that a policy of this
    /// recorded version made, which begins with its number and a hyphen.
    pub fn hashes_for(&self, policy: &str) -> Result<EvidenceHashes, Error> {
        let number = policy.split('-').next().and_then(|of| of.parse().ok());
        if number.is_some_and(|number: u32| number < DISCS_HASHED_SINCE) {
            return self.hashed_with(&self.album);
        }
        if number.is_some_and(|number| number < 10) {
            let on: Vec<_> = self.album.files.iter().map(|file| file.disc).collect();
            return self.hashed_with(&(&self.album, on));
        }
        self.hashes()
    }

    fn hashed_with(&self, describing: &impl Serialize) -> Result<EvidenceHashes, Error> {
        let hash = |json: Vec<u8>| *blake3::hash(&json).as_bytes();
        let identifying = (&self.identifiers, &self.discs, &self.refused);
        Ok(EvidenceHashes {
            identifying: hash(serde_json::to_vec(&identifying)?),
            describing: hash(serde_json::to_vec(describing)?),
        })
    }
}

/// A disc of an album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disc {
    /// Packaging affects the representative, not the identity of the disc.
    #[serde(skip)]
    pub logged: bool,
    /// Barcodes of its CUE sheets.
    #[serde(skip)]
    pub barcodes: BTreeSet<String>,
    /// Which of the album's files are its tracks, by their places from 0.
    pub files: Vec<usize>,
    /// Its table of contents. There is more than one when the logs and sheets
    /// beside those files differ about where its first track starts.
    pub tocs: Vec<Toc>,
    /// Whether some of those files lack the gap at their end that the log has, so
    /// that it may be another disc's. It is written only where it is so, so that
    /// other albums keep their evidence hashes.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gapless: bool,
}

/// The files that count as one: the copies of a track, or a file alone.
type Copies = Vec<i64>;

/// The disc and the track number of each file, by [`file_numbers`].
type Numbers = HashMap<SourceItemKey, (Option<i64>, Option<i64>)>;

/// The library's releases with what each is identified by, as one read of
/// the library found them.
#[derive(Debug)]
pub struct Releases {
    /// The files of each release that are there, in playing order.
    files: BTreeMap<Id, Vec<Copies>>,
    /// The releases that have a track without a file that is there. What the
    /// others say is not what the album is, so nothing is looked up by it.
    incomplete: BTreeSet<Id>,
    facts: HashMap<i64, Facts>,
    /// The disc and the track number of each. One numbered 0 is before its
    /// disc's first track.
    numbers: Numbers,
    discs: HashMap<Id, Vec<Disc>>,
    /// What a listener decided about each.
    by_hand: BTreeMap<Id, ByHand>,
}

impl Releases {
    /// Reads them from the library at `path`, which nothing is writing. The
    /// library is not changed, and one that has yet to be migrated is
    /// refused.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let connection = sqlite::open_read_only_in_place(path)?;
        migrate::verify(&connection, migrate::LIBRARY)?;
        cold::register(&connection)?;
        Self::read(&connection)
    }

    /// Reads them on `connection`, which writes nothing.
    pub fn read(connection: &Connection) -> Result<Self, Error> {
        Self::read_of(connection, None)
    }

    /// Reads the release of this row alone, or all of them. What is told of one is
    /// the same either way.
    pub(crate) fn read_of(connection: &Connection, only: Option<i64>) -> Result<Self, Error> {
        let mut files: BTreeMap<Id, Vec<Track>> = BTreeMap::new();
        // Another file of a track may be there when one is missing, as after
        // an album was ripped again.
        let mut tracks: BTreeMap<(Id, i64), bool> = BTreeMap::new();
        // Tracks without a number come last, in the order they were found:
        // scan by scan, and in one scan by the names of their files.
        let mut there = BTreeSet::new();
        let of_release = match only {
            None => "",
            Some(_) => {
                "AND (ta.release_id = ?1 OR ta.release_id IN (
                        SELECT entity_id FROM entity_successor
                        WHERE successor_id = ?1 AND kind = 'release'))"
            }
        };
        let mut statement = connection.prepare_cached(&format!(
            "SELECT r.public_uuid, ta.id AS track_id, si.id,
                    si.missing_since_ms IS NULL AS is_there
             FROM placement a
             JOIN source_item si ON si.id = a.source_item_id
             JOIN track ta ON ta.id = a.track_id
             LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
             JOIN release r ON r.id = coalesce(srel.successor_id, ta.release_id)
             WHERE si.item_kind = 'file'
               AND si.retired_at_ms IS NULL {of_release}
             ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                      ta.display_track_number IS NULL, ta.display_track_number, ta.id, si.id"
        ))?;
        let mut found = statement.query(params_from_iter(only))?;
        while let Some(row) = found.next()? {
            let release = Id::from_bytes(row.get("public_uuid")?);
            let (track, file): (i64, i64) = (row.get("track_id")?, row.get("id")?);
            let is_there: bool = row.get("is_there")?;
            *tracks.entry((release, track)).or_default() |= is_there;
            if is_there {
                there.insert(file);
                let tracks = files.entry(release).or_default();
                match tracks.last_mut().filter(|last| last.id == track) {
                    Some(last) => last.files.push(file),
                    None => tracks.push(Track {
                        id: track,
                        files: vec![file],
                    }),
                }
            }
        }
        let incomplete = tracks.into_iter().filter(|(_, is_there)| !is_there);
        let incomplete = incomplete.map(|((release, _), _)| release).collect();
        // With the corrections made to the files' tags.
        let (by_hand, (library, layouts)) = match only {
            None => {
                let library = load_in(connection)?.0;
                (by_hand(connection)?, (library, read_discs(connection)?))
            }
            Some(release) => {
                let on = by_hand_about(connection, release)?;
                ([(release, on)].into(), library_of(connection, &there)?)
            }
        };
        let mut decided = BTreeMap::new();
        for (row, on) in by_hand {
            decided.insert(public_id(connection, row)?, on);
        }
        let mut numbers = file_numbers(&library);
        let pregaps = pregaps(&layouts, &library, &files);
        for (file, first) in &pregaps {
            let disc = numbers.get(first).and_then(|(disc, _)| *disc);
            numbers.insert(*file, (disc, Some(0)));
        }
        let items = library.items.into_iter();
        let facts: HashMap<i64, Facts> = items.map(|item| (item.id.raw(), item.facts)).collect();
        let files = files.into_iter();
        let files = files
            .map(|(release, tracks)| {
                let mut files = copies(tracks, &facts, &numbers);
                put_before_first(&mut files, &pregaps);
                (release, files)
            })
            .collect();
        Ok(Self {
            numbers,
            facts,
            discs: discs(&files, &layouts),
            files,
            incomplete,
            by_hand: decided,
        })
    }

    /// Every release that has a file for each of its tracks.
    pub fn ids(&self) -> impl Iterator<Item = Id> {
        let releases = self.files.keys().copied();
        releases.filter(|id| !self.incomplete.contains(id))
    }

    /// The others, of which a track has no file that is there.
    pub fn incomplete(&self) -> impl Iterator<Item = Id> {
        self.incomplete.iter().copied()
    }

    /// Whether a listener chose the album of this release.
    pub(crate) fn is_chosen(&self, release: Id) -> bool {
        let on = self.by_hand.get(&release);
        on.is_some_and(|on| on.chosen.is_some())
    }

    /// What a release is identified by, if it has a file for each of its
    /// tracks.
    pub fn evidence(&self, release: Id) -> Option<Evidence> {
        let is_whole = !self.incomplete.contains(&release);
        is_whole.then(|| self.evidence_there(release)).flatten()
    }

    /// The files of a release that are there, in playing order: each with its copies.
    pub(crate) fn files_of(&self, release: Id) -> &[Vec<i64>] {
        self.files.get(&release).map_or(&[], Vec::as_slice)
    }

    /// What this file says, with its numbers.
    fn numbered(&self, id: i64) -> File {
        let numbers = self.numbers.get(&SourceItemKey::from_raw(id));
        let (disc, track) = numbers.copied().unwrap_or_default();
        let number = |of: Option<i64>| of.and_then(|of| of.try_into().ok());
        File {
            hidden: track == Some(0),
            disc: number(disc),
            number: number(track),
            ..file(id, &self.facts)
        }
    }

    /// What the files of a release say that are there, also when it misses
    /// others.
    pub fn evidence_there(&self, release: Id) -> Option<Evidence> {
        let files = self.files.get(&release)?;
        let all = || files.iter().flatten().filter_map(|id| self.facts.get(id));
        let first = files.iter().filter_map(|copies| copies.first());
        let album = Album {
            names: most_first(all().filter_map(|of| of.album.clone())),
            artists: most_first(all().map(|of| together(&of.album_artist))),
            files: first.map(|id| self.numbered(*id)).collect(),
        };
        let identifiers = files.iter().map(|copies| {
            let facts = copies.iter().filter_map(|id| self.facts.get(id));
            let named: BTreeSet<_> = facts.filter_map(|of| of.release_mbid.as_ref()).collect();
            let named = named
                .into_iter()
                .map(|value| Identifier::given(RELEASE, value));
            named.collect()
        });
        Some(Evidence {
            performers: most_first(all().flat_map(|of| of.performers.iter().cloned())),
            composers: most_first(all().flat_map(|of| of.composers.iter().cloned())),
            identifiers: identifiers.collect(),
            album,
            discs: self.discs.get(&release).cloned().unwrap_or_default(),
            refused: self
                .by_hand
                .get(&release)
                .map(ByHand::refused)
                .unwrap_or_default(),
        })
    }
}

/// The public ID of the entity of this row.
pub(crate) fn public_id(connection: &Connection, entity: i64) -> Result<Id, Error> {
    let id = connection
        .prepare_cached("SELECT public_uuid FROM entity WHERE id = ?1")?
        .query_row([entity], |row| row.get(0))?;
    Ok(Id::from_bytes(id))
}

/// A track of a release, with those of its files that are there.
struct Track {
    id: i64,
    files: Vec<i64>,
}

/// The files of a release that count as one, in playing order: those of each
/// track, when they agree on every track that has several. Otherwise nothing
/// says which of them the album has, so each counts alone.
///
/// Files that sound alike may be on one track of the library and still be two
/// tracks of the album. So copies must have the same `numbers` now, whatever
/// the library shows for the track, and a track number among them. A file that
/// names no disc is on the first.
fn copies(tracks: Vec<Track>, facts: &HashMap<i64, Facts>, numbers: &Numbers) -> Vec<Copies> {
    let agree = tracks.iter().all(|track| {
        if track.files.len() == 1 {
            return true;
        }
        let on = track.files.iter().map(|id| {
            let (disc, track) = *numbers.get(&SourceItemKey::from_raw(*id))?;
            Some((disc.unwrap_or(1), track?))
        });
        let places: HashSet<_> = on.collect();
        let said = track.files.iter().map(|id| file(*id, facts));
        places.len() == 1 && !places.contains(&None) && are_copies(&said.collect::<Vec<_>>())
    });
    let files = tracks.into_iter().map(|track| track.files);
    if agree {
        return files.collect();
    }
    files.flatten().map(|file| vec![file]).collect()
}

/// What this file says, but for its numbers.
fn file(id: i64, facts: &HashMap<i64, Facts>) -> File {
    let Some(facts) = facts.get(&id) else {
        return File::default();
    };
    let title = facts.title.as_ref().or(facts.title_inferred.as_ref());
    File {
        title: title.cloned().unwrap_or_default(),
        artist: together(&facts.artist),
        length_ms: facts.duration_ms.and_then(|length| length.try_into().ok()),
        ..File::default()
    }
}

/// The values of one tag, as a tag of one value would have them.
fn together(names: &[String]) -> String {
    names.join(" & ")
}

/// Each name that is given, the one given most often first.
fn most_first(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut counted: Vec<(String, usize)> = Vec::new();
    for name in names.filter(|name| !name.is_empty()) {
        match counted.iter_mut().find(|(known, _)| *known == name) {
            Some((_, times)) => *times += 1,
            None => counted.push((name, 1)),
        }
    }
    counted.sort_by_key(|(_, times)| std::cmp::Reverse(*times));
    counted.into_iter().map(|(name, _)| name).collect()
}

/// The files of what is before the first track of their disc, each with the file
/// of that track. The layout tells them, whatever number their tags have. Only
/// one that is surely the disc's and has its files to the sector does, as a file
/// so marked may let its album be attached. One of another release than the first
/// track stays as it is, and so does one that a listener gave a number.
fn pregaps(
    layouts: &[InRamDisc],
    library: &Library,
    files: &BTreeMap<Id, Vec<Track>>,
) -> BTreeMap<SourceItemKey, SourceItemKey> {
    let numbered = library.items.iter();
    let numbered = numbered.filter(|item| item.held.contains(&"track_number"));
    let numbered: HashSet<i64> = numbered.map(|item| item.id.raw()).collect();
    let releases = files.iter().flat_map(|(release, tracks)| {
        let files = tracks.iter().flat_map(|track| &track.files);
        files.map(move |file| (*file, *release))
    });
    let releases: HashMap<i64, Id> = releases.collect();
    let known = layouts.iter().filter(|layout| !layout.provisional);
    let found = known.filter_map(|layout| {
        let (file, (_, first)) = (layout.pregap?, *layout.items.first()?);
        let is_beside = releases.get(&file)? == releases.get(&first)?;
        (is_beside && !numbered.contains(&file)).then_some([file, first])
    });
    let found = found.map(|both| both.map(SourceItemKey::from_raw).into());
    found.collect()
}

/// Puts each of the `pregaps` right before the first track of its disc, where
/// they are among these files of a release.
fn put_before_first(files: &mut Vec<Copies>, pregaps: &BTreeMap<SourceItemKey, SourceItemKey>) {
    for (file, first) in pregaps {
        let place_of = |file: &SourceItemKey| {
            let mut files = files.iter();
            files.position(|copies| copies.contains(&file.raw()))
        };
        let (Some(from), Some(to)) = (place_of(file), place_of(first)) else {
            continue;
        };
        if from != to {
            let moved = files.remove(from);
            files.insert(if from < to { to - 1 } else { to }, moved);
        }
    }
}

/// The discs of each release: those of the layouts that place every track on
/// one of its files. One that may not be the disc's, or that is of a single
/// file with the whole disc in it, is left out. One of files without their gaps
/// counts only where no other has any of these.
///
/// Layouts of the very same files, or of copies of them, in the same order, are
/// of one disc. Two that share files in any other way cannot both be right, so
/// a release with such a pair has no known disc. Nor is one that has its files
/// in another order than they are played in a disc of the release.
fn discs(files: &BTreeMap<Id, Vec<Copies>>, layouts: &[InRamDisc]) -> HashMap<Id, Vec<Disc>> {
    let mut places: HashMap<i64, (Id, usize)> = HashMap::new();
    for (release, files) in files {
        for (place, copies) in (0..).zip(files) {
            places.extend(copies.iter().map(|file| (*file, (*release, place))));
        }
    }
    let known = || {
        let layouts = layouts.iter();
        layouts.filter(|of| !of.provisional && !of.whole_file)
    };
    let exact = known().filter(|of| !of.items.is_empty()).map(|of| {
        let files = of.items.iter().map(|(_, item)| *item);
        (of, files.collect::<Vec<_>>(), false)
    });
    let gapless = known().filter(|of| !of.gapless.is_empty());
    let gapless = gapless.map(|of| (of, of.gapless.clone(), true));
    // By their files, in the order of the disc.
    let mut found: HashMap<Id, BTreeMap<Vec<usize>, Disc>> = HashMap::new();
    for (layout, items, gapless) in exact.chain(gapless) {
        let on = items.iter().map(|item| places.get(item));
        let Some(on) = on.collect::<Option<Vec<_>>>() else {
            continue;
        };
        let Some((release, _)) = on
            .first()
            .filter(|(of, _)| on.iter().all(|(id, _)| id == of))
        else {
            continue;
        };
        let files: Vec<usize> = on.iter().map(|(_, place)| *place).collect();
        let discs = found.entry(*release).or_default();
        let mut exact = discs.values().filter(|disc| !disc.gapless);
        if gapless && exact.any(|disc| disc.files.iter().any(|file| files.contains(file))) {
            continue;
        }
        let toc = Toc {
            starts: layout.offsets.clone(),
            lead_out: layout.lead_out,
        };
        // Two copies may each have a log of the one disc.
        let disc = discs.entry(files.clone()).or_insert(Disc {
            logged: false,
            barcodes: BTreeSet::new(),
            files,
            tocs: Vec::new(),
            gapless,
        });
        disc.logged |= layout.found_ways.iter().any(|(method, _)| method == "log");
        disc.barcodes.extend(layout.barcodes.iter().cloned());
        if !disc.tocs.contains(&toc) {
            disc.tocs.push(toc);
        }
    }
    found.retain(|_, discs| {
        let mut taken = HashSet::new();
        discs.keys().flatten().all(|file| taken.insert(*file))
    });
    let discs = found.into_iter().map(|(release, discs)| {
        let discs = discs.into_values().filter(|disc| disc.files.is_sorted());
        (release, discs.collect())
    });
    discs.collect()
}
