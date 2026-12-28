//! One release as `identification.list` shows it, and all that a listener's
//! decision about it would rest on. The list and the writes that keep a
//! decision make it by the same function, and tell by its digest whether the
//! release still is what the listener was shown. See "What was seen" in
//! docs/internals/identification.md.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{
    Identification, IdentificationOutcome, ImageId, LibraryRelease, MatchDecision,
};
use ritornel_domain::identify::{Identifier, Summary, shortened};
use ritornel_store::shown_cover;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::artwork_store::CoverMatch;
use crate::curation_store::corrected_files;
use crate::identification::public_id;
use crate::identification_store::{DecisionOutcome, StoredDecision, decision_about, matched};
use crate::match_decisions::{ByHand, Standing, by_hand_about};
use crate::match_state::state;
use crate::resolver_task::unsigned;
use crate::walk::folder_of;
use crate::{Error, Id, SuggestedCovers};

/// How many dormant choices, and how many refusals, a row lists among others.
const MOST_DECISIONS: usize = 10;

/// How many bytes of either a row lists that was asked for by itself. That is
/// hundreds, and a page stays well within what a message may hold.
const MOST_BYTES: usize = 200 * 1024;

/// One file of a release, in playing order.
#[derive(Debug, Serialize)]
struct RowFile {
    /// Its row, which another file at its place does not have.
    item: i64,
    /// The track that it is of, which another file may be of too.
    of: i64,
    /// Whether the last scan did not find it.
    missing: bool,
    source: i64,
    path: String,
    /// What it held, tags and audio, when it was last read.
    revision: Option<i64>,
    /// The listener's answers that correct its tags.
    corrected: Vec<i64>,
    disc: Option<i64>,
    track: Option<i64>,
}

/// What the discs of one folder's files are told by, as
/// [`layouts`](ritornel_domain::layout::layouts) tells them: every file in it,
/// be it of this release or not, and the rip logs and CUE sheets around.
#[derive(Debug, Serialize)]
struct RowFolder {
    files: Vec<FolderFile>,
    /// Those in it, in the folder above and in each folder inside it.
    sidecars: Vec<Beside>,
}

/// One file of music right in a folder.
#[derive(Debug, Serialize)]
struct FolderFile {
    path: String,
    item: i64,
    missing: bool,
    revision: Option<i64>,
}

/// The rip logs and CUE sheets in one folder.
#[derive(Debug, Clone, Serialize)]
struct Beside {
    folder: String,
    /// Their rows. One whose text changes gets another.
    sidecars: Vec<i64>,
    /// Whether there is a file of music with them, which makes them its own.
    has_music: bool,
}

/// What was found in the background about a release, and when.
pub(crate) type Found = Option<(StoredDecision, i64)>;

/// All there is to a release for a listener to decide about it. Its digest is
/// of every field but the cover, so what is added here is compared as well.
#[derive(Debug, Serialize)]
pub(crate) struct MatchRow {
    /// Its row.
    pub(crate) release: i64,
    /// How the library shows it, if it has it still. Its tracks are counted
    /// by `files`. Its cover is apart.
    shown: Option<LibraryRelease>,
    /// The cover that it shows, which is not compared: one may be downloaded while
    /// the listener looks, and says nothing about which album this is.
    #[serde(skip)]
    cover: Option<ImageId>,
    /// With `folders`, all that [`Evidence`](crate::identification::Evidence)
    /// is made from, but for what was refused.
    files: Vec<RowFile>,
    folders: Vec<RowFolder>,
    /// What was found in the background, and when, unless it was refused. A
    /// choice goes before it.
    found: Found,
    /// What the listener decided about its files.
    pub(crate) on: ByHand,
}

/// Reads rows, each by what it needs and no more: nothing is read of a release
/// that no row is made for.
pub(crate) struct RowReader<'a> {
    connection: &'a Connection,
    /// The answers that correct each file's tags.
    corrected: HashMap<i64, Vec<i64>>,
    /// What is in each folder that was looked into, as releases share those
    /// above theirs.
    beside: RefCell<HashMap<(i64, String), Beside>>,
}

impl MatchRow {
    /// The value that stands for all of it.
    pub(crate) fn seen(&self) -> Result<String, Error> {
        let digest = blake3::hash(&serde_json::to_vec(self)?);
        Ok(digest.to_hex().to_string())
    }

    /// Its files, by their rows and in that order.
    pub(crate) fn items(&self) -> Vec<i64> {
        let mut items: Vec<i64> = self.files.iter().map(|file| file.item).collect();
        items.sort_unstable();
        items
    }

    /// How many tracks its files are of, and how many of those have no file
    /// that is there. An album that was ripped again keeps the files of the old
    /// rip as missing, and has all its tracks.
    fn tracks(&self) -> (usize, usize) {
        let mut tracks: BTreeMap<i64, bool> = BTreeMap::new();
        for file in &self.files {
            *tracks.entry(file.of).or_default() |= !file.missing;
        }
        let missing = tracks.values().filter(|is_there| !**is_there).count();
        (tracks.len(), missing)
    }

    /// The album at the service that it shows under this ID.
    pub(crate) fn offered(&self, id: &Identifier) -> Option<Summary> {
        let shown = match (&self.on.chosen, &self.found) {
            (Some(choice), _) => vec![choice.record.summary()],
            (None, Some((found, _))) => found.named().collect(),
            (None, None) => return None,
        };
        shown.into_iter().find(|of| of.id() == Some(id))
    }

    /// It, as a client is given it, `alone` or among others. `lookups` says
    /// whether the hub looks albums up by itself.
    pub(crate) fn listed(
        &self,
        connection: &Connection,
        lookups: bool,
        alone: bool,
    ) -> Result<Identification, Error> {
        let on = &self.on;
        let last = on.refusals.iter().chain(&on.dormant).map(|of| of.at_ms);
        let (dormant_choices, more_dormant_choices) = decisions(&on.dormant, alone)?;
        let (refusals, more_refusals) = decisions(&on.refusals, alone)?;
        let (tracks, missing) = self.tracks();
        let outcome = outcome(self.found.as_ref().map(|(found, _)| found), on);
        let is_looked_up = || lookups && tracks > 0 && missing == 0;
        let mut row = Identification {
            release_id: public_id(connection, self.release)?.into(),
            seen: self.seen()?,
            release: self.shown.clone().map(|shown| LibraryRelease {
                title: shown.title.map(shortened),
                artist: shown.artist.map(shortened),
                track_count: count(tracks),
                missing_track_count: count(missing),
                image_id: self.cover,
                ..shown
            }),
            state: Some(state(&outcome, is_looked_up)),
            outcome,
            step: None,
            reason: None,
            matched: None,
            tied: Vec::new(),
            near: None,
            decided_at_ms: unsigned(last.max().unwrap_or_default()),
            choice_decision_id: None,
            dormant_choices,
            more_dormant_choices,
            refusals,
            more_refusals,
        };
        if let Some(choice) = &on.chosen {
            row.matched = Some(matched(choice.record.summary()));
            row.decided_at_ms = unsigned(choice.at_ms);
            row.choice_decision_id = Some(choice.id.into());
        } else if let Some((found, at_ms)) = &self.found {
            row.step.clone_from(&found.step);
            row.reason.clone_from(&found.reason);
            row.matched = found.matched.as_ref().map(|of| {
                let mut summary = of.summary();
                if found.outcome == DecisionOutcome::Attached {
                    summary.country = None;
                    summary.formats.clear();
                }
                matched(summary)
            });
            row.tied = found
                .tied
                .iter()
                .map(|of| matched(of.summary.clone()))
                .collect();
            row.near = found
                .near
                .as_ref()
                .map(|of| ritornel_contract::RejectedRelease {
                    candidate: matched(of.candidate.summary.clone()),
                    delta: of.delta.clone(),
                });
            row.decided_at_ms = unsigned(*at_ms);
        }
        Ok(row)
    }
}

/// The last of these decisions, the oldest first, and how many more there are.
fn decisions(all: &[Standing], alone: bool) -> Result<(Vec<MatchDecision>, u32), Error> {
    let mut last = Vec::new();
    let mut bytes = 0;
    for of in all.iter().rev() {
        let decision = MatchDecision {
            decision_id: of.id.into(),
            release: matched(of.record.summary()),
        };
        bytes += serde_json::to_vec(&decision)?.len();
        let is_full = bytes > MOST_BYTES || !alone && last.len() == MOST_DECISIONS;
        if is_full {
            break;
        }
        last.push(decision);
    }
    last.reverse();
    let more = all.len() - last.len();
    Ok((last, count(more)))
}

fn count(many: usize) -> u32 {
    u32::try_from(many).unwrap_or(u32::MAX)
}

/// How the library shows the release of this row, if it has it still, and its
/// cover.
fn shown(
    connection: &Connection,
    release: i64,
) -> Result<Option<(LibraryRelease, Option<ImageId>)>, Error> {
    let shown = connection
        .prepare_cached(concat!(
            "SELECT r.display_title, r.display_year, c.display_text, p.public_uuid
             FROM release r
             LEFT JOIN artist_credit c ON c.id = r.display_artist_credit_id
             LEFT JOIN artwork_display ad
               ON ad.subject_kind = 'album_cover' AND ad.entity_id = r.id
             LEFT JOIN image p ON p.id = ",
            shown_cover!("r", "ad"),
            " WHERE r.id = ?1"
        ))?
        .query_row([release], |row| {
            let image: Option<[u8; 16]> = row.get("public_uuid")?;
            let release = LibraryRelease {
                title: row.get("display_title")?,
                artist: row.get("display_text")?,
                year: row.get("display_year")?,
                image_id: None,
                track_count: 0,
                missing_track_count: 0,
            };
            Ok((release, image.map(|id| Id::from_bytes(id).into())))
        })
        .optional()?;
    Ok(shown)
}

impl<'a> RowReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> Result<Self, Error> {
        Ok(Self {
            connection,
            corrected: corrected_files(connection)?,
            beside: RefCell::default(),
        })
    }

    /// Reads the release of this row, with what was [`found`] about it and what
    /// was decided `on` it.
    pub(crate) fn read(&self, release: i64, found: Found, on: ByHand) -> Result<MatchRow, Error> {
        let files = self.files(release)?;
        let folders: BTreeSet<(i64, &str)> = files
            .iter()
            .map(|file| (file.source, folder_of(&file.path)))
            .collect();
        let folders = folders
            .into_iter()
            .map(|(source, folder)| self.folder(source, folder));
        let (shown, cover) = shown(self.connection, release)?.unzip();
        Ok(MatchRow {
            release,
            shown,
            cover: cover.flatten(),
            folders: folders.collect::<Result<_, _>>()?,
            files,
            found,
            on,
        })
    }

    /// The files on the release of this row, those that are missing among
    /// them.
    fn files(&self, release: i64) -> Result<Vec<RowFile>, Error> {
        let files = self
            .connection
            .prepare_cached(
                "SELECT si.id, si.source_id, si.provider_key, si.current_revision_id,
                        si.missing_since_ms IS NOT NULL AS missing,
                        ta.id AS track_id, ta.display_disc_number, ta.display_track_number
                 FROM track ta
                 JOIN placement a ON a.track_id = ta.id
                 JOIN source_item si ON si.id = a.source_item_id
                 WHERE (ta.release_id = ?1 OR ta.release_id IN (
                          SELECT entity_id FROM entity_successor
                          WHERE successor_id = ?1 AND kind = 'release'))
                   AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
                 ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                          ta.display_track_number IS NULL, ta.display_track_number, ta.id, si.id",
            )?
            .query_map([release], |row| {
                let item = row.get("id")?;
                Ok(RowFile {
                    item,
                    of: row.get("track_id")?,
                    missing: row.get("missing")?,
                    source: row.get("source_id")?,
                    path: row.get("provider_key")?,
                    revision: row.get("current_revision_id")?,
                    corrected: self.corrected.get(&item).cloned().unwrap_or_default(),
                    disc: row.get("display_disc_number")?,
                    track: row.get("display_track_number")?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(files)
    }

    /// What the discs in a folder of music are told by.
    fn folder(&self, source: i64, folder: &str) -> Result<RowFolder, Error> {
        let mut around: BTreeSet<&str> = [folder].into();
        around.extend(parent(folder));
        let inside = self.sidecars_under(source, folder)?;
        let inside = inside.iter().map(|(path, _)| folder_of(path));
        around.extend(inside.filter(|of| parent(of) == Some(folder)));
        let mut sidecars = Vec::new();
        for of in around {
            let beside = self.beside(source, of)?;
            if !beside.sidecars.is_empty() {
                sidecars.push(beside);
            }
        }
        // With none around, no disc is told, whatever files there are.
        let files = if sidecars.is_empty() {
            Vec::new()
        } else {
            self.music_in(source, folder)?
        };
        Ok(RowFolder { files, sidecars })
    }

    /// The rip logs and CUE sheets in one folder, which is looked into once.
    fn beside(&self, source: i64, folder: &str) -> Result<Beside, Error> {
        let place = (source, folder.to_owned());
        if let Some(known) = self.beside.borrow().get(&place) {
            return Ok(known.clone());
        }
        let mut sidecars = self.sidecars_under(source, folder)?;
        sidecars.retain(|(path, _)| folder_of(path) == folder);
        let has_music = !sidecars.is_empty() && !self.music_in(source, folder)?.is_empty();
        let beside = Beside {
            folder: folder.to_owned(),
            sidecars: sidecars.into_iter().map(|(_, row)| row).collect(),
            has_music,
        };
        self.beside.borrow_mut().insert(place, beside.clone());
        Ok(beside)
    }

    /// The path and row of each rip log and CUE sheet that is there, in a
    /// folder and in all that are inside it.
    fn sidecars_under(&self, source: i64, folder: &str) -> Result<Vec<(String, i64)>, Error> {
        let (from, to) = within(folder);
        let sidecars = self
            .connection
            .prepare_cached(
                "SELECT rel_path, id FROM sidecar
                 WHERE source_id = ?1 AND current = 1 AND missing_since_ms IS NULL
                   AND rel_path >= ?2 AND rel_path < ?3
                 ORDER BY rel_path",
            )?
            .query_map((source, from, to), |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(sidecars)
    }

    /// The files of music right in a folder, those that are missing among them.
    fn music_in(&self, source: i64, folder: &str) -> Result<Vec<FolderFile>, Error> {
        let (from, to) = within(folder);
        let mut music: Vec<FolderFile> = self
            .connection
            .prepare_cached(
                "SELECT provider_key, id, current_revision_id,
                        missing_since_ms IS NOT NULL AS missing
                 FROM source_item
                 WHERE source_id = ?1 AND item_kind = 'file' AND retired_at_ms IS NULL
                   AND provider_key >= ?2 AND provider_key < ?3
                 ORDER BY provider_key",
            )?
            .query_map((source, from, to), |row| {
                Ok(FolderFile {
                    path: row.get("provider_key")?,
                    item: row.get("id")?,
                    missing: row.get("missing")?,
                    revision: row.get("current_revision_id")?,
                })
            })?
            .collect::<Result<_, _>>()?;
        music.retain(|file| folder_of(&file.path) == folder);
        Ok(music)
    }
}

/// The folder that a folder is in: none for the root.
pub(crate) fn parent(folder: &str) -> Option<&str> {
    (!folder.is_empty()).then(|| folder_of(folder))
}

/// The first path in a folder, and one after the last.
pub(crate) fn within(folder: &str) -> (String, String) {
    if folder.is_empty() {
        return (String::new(), char::MAX.to_string());
    }
    // The character after the slash.
    (format!("{folder}/"), format!("{folder}0"))
}

/// The outcome that a row shows, which takes nothing else of it.
pub(crate) fn outcome(found: Option<&StoredDecision>, on: &ByHand) -> IdentificationOutcome {
    outcome_of(found.map(|found| found.outcome), on.chosen.is_some())
}

/// The outcome of a release about which this was found, or for which an album was
/// chosen.
pub(crate) fn outcome_of(found: Option<DecisionOutcome>, is_chosen: bool) -> IdentificationOutcome {
    match found {
        _ if is_chosen => IdentificationOutcome::Chosen,
        Some(found) => IdentificationOutcome::parse(found.as_str()),
        None => IdentificationOutcome::Pending,
    }
}

/// What was found in the background about the release of this row, and when,
/// unless the release or its album was refused. The next check withdraws such
/// a match, and one beside a choice, which goes before it.
pub(crate) fn found(connection: &Connection, release: i64, on: &ByHand) -> Result<Found, Error> {
    let found = decision_about(connection, release)?;
    Ok(found.filter(|(found, _)| !is_refused(found, on)))
}

/// What the covers of the release of this row are looked for by: what a listener chose,
/// or else what was attached and not refused, or was only suggested where that counts.
pub(crate) fn cover_match(
    connection: &Connection,
    release: i64,
    SuggestedCovers(by_suggestion): SuggestedCovers,
) -> Result<CoverMatch, Error> {
    let on = by_hand_about(connection, release)?;
    if let Some(choice) = &on.chosen {
        return Ok(CoverMatch {
            ids: choice.record.summary().into(),
            is_suggested: false,
        });
    }
    let Some((found, _)) = found(connection, release, &on)? else {
        return Ok(CoverMatch::default());
    };
    let is_suggested = match found.outcome {
        DecisionOutcome::Attached => false,
        DecisionOutcome::Suggested if by_suggestion => true,
        DecisionOutcome::Suggested | DecisionOutcome::Tie | DecisionOutcome::Nothing => {
            return Ok(CoverMatch::default());
        }
    };
    let ids = found.matched.map(|of| of.summary().into());
    Ok(CoverMatch {
        is_suggested: is_suggested && ids.is_some(),
        ids: ids.unwrap_or_default(),
    })
}

/// Whether the listener refused what was found, or the album of it.
pub(crate) fn is_refused(found: &StoredDecision, on: &ByHand) -> bool {
    let refused = on.refused();
    let is_refused = |of: Summary| {
        let mut ids = of.edition.iter().chain(&of.album);
        ids.any(|id| refused.contains(id))
    };
    !refused.is_empty()
        && found
            .named()
            .chain(found.near.iter().map(|n| n.candidate.summary.clone()))
            .any(is_refused)
}
