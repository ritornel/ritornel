//! What an album's release is identified by: what its files say, and the
//! discs that the rip logs and CUE sheets beside them describe. It only
//! reads. `identification_store.rs` stores what was decided by it. See
//! docs/internals/identification.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use ritornel_domain::Facts;
use ritornel_domain::identify::{Album, File, Identifier};
use ritornel_domain::layout::Toc;
use ritornel_store::{cold, migrate, sqlite};
use rusqlite::Connection;
use serde::Serialize;

use crate::match_decisions::{ByHand, by_hand};
use crate::resolver_task::{InRamDisc, load_in, read_discs, rows};
use crate::{Error, Id};

/// The scheme of the release IDs that files are tagged with.
const RELEASE: &str = "musicbrainz:release";

/// What one release of the library is identified by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    /// What its files say, in playing order.
    pub album: Album,
    /// The identifiers that each of those files carries.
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
    /// Of the names, titles, artists and lengths, which are compared.
    pub describing: [u8; 32],
}

impl Evidence {
    /// The hashes that a decision is stored with, to tell what has changed
    /// since.
    pub fn hashes(&self) -> Result<EvidenceHashes, Error> {
        let hash = |json: Vec<u8>| *blake3::hash(&json).as_bytes();
        let identifying = (&self.identifiers, &self.discs, &self.refused);
        Ok(EvidenceHashes {
            identifying: hash(serde_json::to_vec(&identifying)?),
            describing: hash(serde_json::to_vec(&self.album)?),
        })
    }
}

/// A disc of an album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disc {
    /// Which of the album's files are its tracks, by their places from 0.
    pub files: Vec<usize>,
    /// Its table of contents. There is more than one when the logs and sheets
    /// beside those files differ about where its first track starts.
    pub tocs: Vec<Toc>,
}

/// The library's releases with what each is identified by, as one read of
/// the library found them.
#[derive(Debug)]
pub struct Releases {
    /// The files of each release that are there, in playing order.
    files: BTreeMap<Id, Vec<i64>>,
    /// The releases that have a track without a file that is there. What the
    /// others say is not what the album is, so nothing is looked up by it.
    incomplete: BTreeSet<Id>,
    facts: HashMap<i64, Facts>,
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
        let mut files: BTreeMap<Id, Vec<i64>> = BTreeMap::new();
        // Another file of a track may be there when one is missing, as after
        // an album was ripped again.
        let mut tracks: BTreeMap<(Id, i64), bool> = BTreeMap::new();
        // Tracks without a number come last, in the order they were found:
        // scan by scan, and in one scan by the names of their files.
        for (release, track, file, is_there) in rows(
            connection,
            "SELECT r.public_uuid, ta.id AS track_id, si.id,
                    si.missing_since_ms IS NULL AS is_there
             FROM placement a
             JOIN source_item si ON si.id = a.source_item_id
             JOIN track ta ON ta.id = a.track_id
             LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
             JOIN release r ON r.id = coalesce(srel.successor_id, ta.release_id)
             WHERE si.item_kind = 'file'
               AND si.retired_at_ms IS NULL
             ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                      ta.display_track_number IS NULL, ta.display_track_number, ta.id, si.id",
            |row| {
                let release: [u8; 16] = row.get("public_uuid")?;
                let (track, file): (i64, i64) = (row.get("track_id")?, row.get("id")?);
                let is_there: bool = row.get("is_there")?;
                Ok((Id::from_bytes(release), track, file, is_there))
            },
        )? {
            *tracks.entry((release, track)).or_default() |= is_there;
            if is_there {
                files.entry(release).or_default().push(file);
            }
        }
        let incomplete = tracks.into_iter().filter(|(_, is_there)| !is_there);
        let incomplete = incomplete.map(|((release, _), _)| release).collect();
        let mut decided = BTreeMap::new();
        for (row, on) in by_hand(connection)? {
            decided.insert(public_id(connection, row)?, on);
        }
        // With the corrections made to the files' tags.
        let (library, _) = load_in(connection)?;
        let items = library.items.into_iter();
        Ok(Self {
            facts: items.map(|item| (item.id.raw(), item.facts)).collect(),
            discs: discs(&files, &read_discs(connection)?),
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

    /// What the files of a release say that are there, also when it misses
    /// others.
    pub(crate) fn evidence_there(&self, release: Id) -> Option<Evidence> {
        let items = self.files.get(&release)?;
        let nothing = Facts::default();
        let facts: Vec<&Facts> = items
            .iter()
            .map(|item| self.facts.get(item).unwrap_or(&nothing))
            .collect();
        let album = Album {
            names: most_first(facts.iter().filter_map(|of| of.album.clone())),
            artists: most_first(facts.iter().map(|of| together(&of.album_artist))),
            files: facts.iter().map(|of| file(of)).collect(),
        };
        let identifiers = facts.iter().map(|of| {
            let release = of.release_mbid.iter().map(|value| Identifier {
                scheme: RELEASE.to_owned(),
                value: value.clone(),
            });
            release.collect()
        });
        Some(Evidence {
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

fn file(facts: &Facts) -> File {
    let title = facts.title.as_ref().or(facts.title_inferred.as_ref());
    File {
        title: title.cloned().unwrap_or_default(),
        artist: together(&facts.artist),
        length_ms: facts.duration_ms.and_then(|length| length.try_into().ok()),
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

/// The discs of each release: those of the layouts that place every track on
/// one of its files. One that may not be the disc's, or that is of a single
/// file with the whole disc in it, is left out.
///
/// Layouts of the very same files, in the same order, are of one disc. Two that
/// share files in any other way cannot both be right, so a release with such a
/// pair has no known disc. Nor is one that has its files in another order than
/// they are played in a disc of the release.
fn discs(files: &BTreeMap<Id, Vec<i64>>, layouts: &[InRamDisc]) -> HashMap<Id, Vec<Disc>> {
    let mut places: HashMap<i64, (Id, usize)> = HashMap::new();
    for (release, files) in files {
        places.extend(
            (0..)
                .zip(files)
                .map(|(place, file)| (*file, (*release, place))),
        );
    }
    // By their files, in the order of the disc.
    let mut found: HashMap<Id, BTreeMap<Vec<usize>, Vec<Toc>>> = HashMap::new();
    for layout in layouts
        .iter()
        .filter(|of| !of.provisional && !of.whole_file)
    {
        let on = layout.items.iter().map(|(_, item)| places.get(item));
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
        discs.entry(files).or_default().push(Toc {
            starts: layout.offsets.clone(),
            lead_out: layout.lead_out,
        });
    }
    found.retain(|_, discs| {
        let mut taken = HashSet::new();
        discs.keys().flatten().all(|file| taken.insert(*file))
    });
    let discs = found.into_iter().map(|(release, discs)| {
        let discs = discs.into_iter().filter(|(files, _)| files.is_sorted());
        let discs = discs.map(|(files, tocs)| Disc { files, tocs });
        (release, discs.collect())
    });
    discs.collect()
}
