//! What the resolver joins artists and albums by besides the files: what each
//! release is matched to, who the matched releases credit, and the disc sets
//! put together from them. See "Reconciliation" in docs/internals/identity.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::Id;
use ritornel_domain::identify::{Candidate, Identifier, Policy as MatchPolicy};
use ritornel_domain::key::{ReleaseKey, SourceItemKey};
use ritornel_domain::library::{CreditedArtist, DiscSet, Item, Library, Matched, Ref};
use ritornel_domain::{Policy, reconcile};
use ritornel_store::{InvalidationSet, WriteScope, active_curation_rows};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::artist_ids::{ArtistReader, RELEASE};
use crate::credit_store::{
    Document, MatchIds, Said, Subject, document, held_parts, matches, unpacked,
};
use crate::curation_store::{DecisionKind, insert_row, resolved_releases_by_item};
use crate::identification::{Evidence, Releases, public_id};
use crate::identification_store::{StoredDecision, decision_about};
use crate::library_store::Write;
use crate::match_decisions::by_hand;
use crate::resolver_task::{Plan, ResidentCatalog, load_files, reset_answers_for_undo};
use crate::scan_store::VERSIONS_SETTING;
use crate::{Catalog, Error, WriteRequest};

/// The scheme of an album at MusicBrainz.
const RELEASE_GROUP: &str = "musicbrainz:release-group";

/// The setting that holds the last [`Note`].
const NOTE_SETTING: &str = "identity.reconciled";

/// How far everything that is read here had come: another count or revision of
/// any of it is another mark. The files are among it, as where they are, what they are
/// called and the logs beside them say which are the discs of one release.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EvidenceMark([i64; 7]);

/// What a look for joins found nothing to do for: how far all that they are made from had
/// come, and the rules they are made by, as JSON. It is kept in the library, so that a
/// start need not look again. Every release of the program counts as other rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note(String);

pub(crate) fn evidence_mark(connection: &Connection) -> Result<EvidenceMark, Error> {
    let mark = connection
        .prepare_cached(
            "SELECT (SELECT count(*) FROM release_identification),
                    (SELECT coalesce(max(rev), 0) FROM release_identification),
                    (SELECT count(*) FROM credit_document WHERE source = 'musicbrainz'),
                    (SELECT coalesce(max(rev), 0) FROM credit_document
                     WHERE source = 'musicbrainz'),
                    (SELECT coalesce(max(id), 0) FROM curation_decision),
                    (SELECT coalesce(max(rev), 0) FROM sidecar),
                    (SELECT projected_catalog_revision FROM library_meta WHERE id = 1)",
        )?
        .query_row([], |row| {
            Ok([
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ])
        })?;
    Ok(EvidenceMark(mark))
}

/// The artists that were read of each MusicBrainz release, with the revision
/// of the document that they were read from.
pub(crate) type CreditCache = HashMap<String, (i64, Vec<CreditedArtist>)>;

fn matched_at(ids: MatchIds) -> Matched {
    let of = |id: Option<Identifier>, scheme: &str| {
        id.filter(|id| id.scheme == scheme).map(|id| id.value)
    };
    Matched {
        release: of(ids.edition, RELEASE),
        album: of(ids.album, RELEASE_GROUP),
    }
}

/// Gives the library what its releases are matched to, and who those are by.
/// Documents that were read before are not read again.
pub(crate) fn load(
    connection: &Connection,
    reader: ArtistReader,
    cache: &mut CreditCache,
    library: &mut Library,
) -> Result<(), Error> {
    library.matched = matches(connection)?
        .into_iter()
        .map(|(release, ids)| (ReleaseKey::from_raw(release), matched_at(ids)))
        .collect();
    let releases = library.matched.values();
    let releases = releases.filter_map(|of| of.release.clone());
    let sets = library.disc_sets.iter().map(|set| set.release.clone());
    let wanted: BTreeSet<String> = releases.chain(sets).collect();
    let mut statement = connection.prepare_cached(
        "SELECT value, rev FROM credit_document
         WHERE source = 'musicbrainz' AND scheme = ?1 AND outcome = 'found'",
    )?;
    let there = statement.query_map([RELEASE], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let there: HashMap<String, i64> = there.collect::<Result<_, _>>()?;
    cache.retain(|id, (rev, _)| wanted.contains(id) && there.get(id) == Some(rev));
    let mut body = connection.prepare_cached(
        "SELECT document_zstd FROM credit_document
         WHERE source = 'musicbrainz' AND scheme = ?1 AND value = ?2",
    )?;
    for id in wanted {
        if let Some(&rev) = there.get(&id)
            && !cache.contains_key(&id)
        {
            let packed = body.query_row((RELEASE, &id), |row| row.get(0))?;
            cache.insert(id, (rev, (reader.read)(&unpacked(packed))));
        }
    }
    library.credited = cache
        .iter()
        .map(|(id, (_, artists))| (id.clone(), artists.clone()))
        .collect();
    Ok(())
}

/// One disc of a set, as `curation_decision` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDisc {
    /// Its number in the release.
    pub disc: i64,
    /// What it is called, where that is not what the release is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Its files.
    pub items: Vec<i64>,
}

/// Folders that are together the discs of one release at MusicBrainz.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSet {
    /// The release that has them all, and its release group.
    pub release: String,
    /// Its release group.
    pub album: String,
    /// The discs, in order.
    pub discs: Vec<SetDisc>,
}

impl StoredSet {
    /// The set as the library has it now, unless a person keeps its discs apart or
    /// answered about its files.
    pub(crate) fn in_force(&self, library: &Library) -> Option<DiscSet> {
        let discs = self.discs.iter().map(|disc| {
            let files = disc.items.iter().copied().map(SourceItemKey::from_raw);
            (disc.disc, files.collect())
        });
        reconcile::disc_set(library, &self.release, discs.collect())
    }

    fn files(&self) -> impl Iterator<Item = i64> {
        self.discs
            .iter()
            .flat_map(|disc| disc.items.iter().copied())
    }
}

/// The disc sets that nothing withdrew, by row.
pub(crate) fn stored_sets(connection: &Connection) -> Result<Vec<(i64, StoredSet)>, Error> {
    active_curation_rows(connection, DecisionKind::DiscSet.as_str())?
        .into_iter()
        .map(|(row, record)| Ok((row, serde_json::from_str(&record)?)))
        .collect()
}

/// The set in force that these files of one release are the discs of.
pub(crate) fn set_in_force(
    connection: &Connection,
    files: &BTreeSet<i64>,
) -> Result<Option<StoredSet>, Error> {
    let sets = stored_sets(connection)?.into_iter().map(|(_, set)| set);
    let set = sets.rev().find(|set| {
        let on = |disc: &&SetDisc| disc.items.iter().any(|item| files.contains(item));
        set.discs.iter().filter(on).count() > 1
    });
    let Some(set) = set else { return Ok(None) };
    let all = files.iter().copied().chain(set.files()).collect();
    let in_force = load_files(connection, &all)?.disc_sets;
    let is_it = in_force.iter().any(|of| of.release == set.release);
    Ok(is_it.then_some(set))
}

/// What the audio of files is, as far as it says that they came from one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSource {
    /// What it is encoded by. It is empty for every lossless codec, as they hold the same.
    lossy_codec: String,
    sample_rate_hz: i64,
    bit_depth: Option<i64>,
    /// Whether a rip log or a CUE sheet is beside every file.
    is_rip: bool,
}

/// A release that may be some discs of a set.
#[derive(Debug)]
pub struct SetPart {
    /// It.
    pub release: Id,
    /// What it is matched to at MusicBrainz, and the album of that.
    pub edition: Option<String>,
    /// The match with its tracks, where it was not a listener that chose it.
    pub matched: Option<Candidate>,
    /// Whether it is only suggested, as the release has other discs of audio.
    pub is_held: bool,
    /// What its files say.
    pub evidence: Evidence,
    /// The rows of each of those files and its copies.
    pub files: Vec<Vec<i64>>,
    /// What its audio is. There is none when its files differ.
    pub source: Option<AudioSource>,
    /// The folders its files are in.
    pub folders: BTreeSet<String>,
}

/// The releases that are matched to one album.
#[derive(Debug)]
pub struct SetParts {
    /// The album's release group.
    pub album: String,
    /// They.
    pub parts: Vec<SetPart>,
    /// The folders that files of any other release are in.
    pub others: BTreeSet<String>,
}

fn audio_source(
    connection: &Connection,
    files: &[i64],
    is_rip: bool,
) -> Result<Option<AudioSource>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT DISTINCT CASE WHEN aa.lossless THEN '' ELSE aa.codec END AS lossy_codec,
                aa.sample_rate_hz, aa.bit_depth
         FROM source_item si
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         WHERE si.id IN (SELECT value FROM json_each(?1))",
    )?;
    let found = statement.query_map([serde_json::to_string(files)?], |row| {
        Ok(AudioSource {
            lossy_codec: row.get("lossy_codec")?,
            sample_rate_hz: row.get("sample_rate_hz")?,
            bit_depth: row.get("bit_depth")?,
            is_rip,
        })
    })?;
    let mut found: Vec<AudioSource> = found.collect::<Result<_, _>>()?;
    let one = found.pop();
    Ok(one.filter(|_| found.is_empty()))
}

/// The releases that share an album with another by their matches, for discs of one
/// release to be found among them. One that is only suggested to be a disc of a release is
/// among them when it `stands`.
fn set_parts(
    connection: &Connection,
    resident: &ResidentCatalog,
    stands: impl Fn(&StoredDecision) -> bool,
) -> Result<Vec<SetParts>, Error> {
    let library = &resident.library;
    // The library may have been read before this, and the decisions stored in between.
    let is_matched = |row: &i64| library.matched.contains_key(&ReleaseKey::from_raw(*row));
    let held = held_parts(connection, stands, |_| true)?.into_iter();
    let held = held.filter(|(row, _)| !is_matched(row));
    let held: BTreeMap<i64, Matched> = held.map(|(row, ids)| (row, matched_at(ids))).collect();
    let matched = library.matched.iter().map(|(row, of)| (row.raw(), of));
    let matched = matched.chain(held.iter().map(|(row, of)| (*row, of)));
    let mut albums: BTreeMap<&str, Vec<(i64, Option<&String>)>> = BTreeMap::new();
    for (release, of) in matched {
        if let Some(album) = &of.album {
            let releases = albums.entry(album).or_default();
            releases.push((release, of.release.as_ref()));
        }
    }
    albums.retain(|_, releases| releases.len() > 1);
    if albums.is_empty() {
        return Ok(Vec::new());
    }
    let mut on: BTreeMap<i64, BTreeSet<&str>> = BTreeMap::new();
    for item in library.items.iter().filter(|item| !item.retired) {
        // Those on no release are others, too.
        let release = resident.canonical_release_of(item).unwrap_or_default();
        on.entry(release).or_default().insert(&item.folder);
    }
    let mut all = Vec::new();
    for (album, mut releases) in albums {
        releases.sort_unstable();
        let mut parts = Vec::new();
        for (row, edition) in &releases {
            let release = public_id(connection, *row)?;
            let read = Releases::read_of(connection, Some(*row))?;
            let Some(evidence) = read.evidence(release) else {
                continue;
            };
            let files = read.files_of(release).to_vec();
            let every: Vec<i64> = files.iter().flatten().copied().collect();
            let ripped = evidence.discs.iter().map(|disc| disc.files.len());
            let is_rip = ripped.sum::<usize>() == files.len();
            let decision = decision_about(connection, *row)?;
            parts.push(SetPart {
                release,
                edition: edition.cloned(),
                matched: decision.and_then(|(decision, _)| decision.matched),
                is_held: held.contains_key(row),
                source: audio_source(connection, &every, is_rip)?,
                folders: on
                    .get(row)
                    .into_iter()
                    .flatten()
                    .map(|of| (*of).to_owned())
                    .collect(),
                evidence,
                files,
            });
        }
        let is_here = |row: &i64| releases.iter().any(|(release, _)| release == row);
        let others = on.iter().filter(|(row, _)| !is_here(row));
        all.push(SetParts {
            album: album.to_owned(),
            parts,
            others: others
                .flat_map(|(_, of)| of)
                .map(|of| (*of).to_owned())
                .collect(),
        });
    }
    Ok(all)
}

/// Whether the files of a set are all on one release.
fn is_one_release(set: &DiscSet, on: &HashMap<i64, Ref<ReleaseKey>>) -> bool {
    let files = set.discs.iter().flat_map(|(_, files)| files);
    let releases: HashSet<_> = files.filter_map(|file| on.get(&file.raw())).collect();
    releases.len() < 2
}

impl ResidentCatalog {
    /// Those of these sets that would each be one release here. A person may have said
    /// otherwise, or edited two of their releases, which then stay two.
    fn effective_sets(
        &self,
        mut sets: Vec<StoredSet>,
        policy: &Policy,
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<Vec<StoredSet>, Error> {
        sets.retain(|set| set.in_force(&self.library).is_some());
        if sets.is_empty() {
            return Ok(sets);
        }
        // With these alone, as any other set of their files makes room for them.
        let mut decisions = self.raw_curation.clone();
        let kind = DecisionKind::DiscSet.as_str();
        decisions.retain(|(_, of, _)| of != kind);
        for set in &sets {
            decisions.push((i64::MAX, kind.to_owned(), serde_json::to_string(set)?));
        }
        let mut library = self.library.clone();
        reset_answers_for_undo(&mut library, &self.base_facts, &decisions, &HashSet::new())?;
        let resolved = ritornel_domain::resolve_unless(&library, policy, check)?;
        let on = resolved_releases_by_item(&resolved, &library);
        sets.retain(|set| {
            let set = set.in_force(&library);
            set.is_some_and(|set| is_one_release(&set, &on))
        });
        Ok(sets)
    }
}

impl Catalog {
    /// The releases that may be discs of one another, in groups of one album. `stands` says
    /// whether a match that is only held as a part of a set would be attached otherwise.
    pub fn set_parts(
        &self,
        stands: impl Fn(&StoredDecision) -> bool,
    ) -> Result<Vec<SetParts>, Error> {
        self.resolver.with_resident_unless_stopped(|resident| {
            self.read_snapshot(|connection| set_parts(connection, resident, stands))
        })
    }

    /// The document of MusicBrainz about this release.
    pub fn release_document(&self, release: &str) -> Result<Option<Document>, Error> {
        let of = Subject {
            source: "musicbrainz".to_owned(),
            id: Identifier::given(RELEASE, release),
        };
        let found = self.read(|connection| document(connection, &of))?;
        let found = found.map(|(document, _)| document);
        Ok(found.filter(|document| matches!(document.said, Said::Found(_))))
    }

    /// The note to keep of a look now, unless it is the one that [`Catalog::reconcile`]
    /// kept last: then nothing has changed that artists and albums are joined by.
    pub fn unreconciled(&self, policy: &MatchPolicy) -> Result<Option<Note>, Error> {
        // To catch up looks at every file, also where there is nothing to catch up with.
        if self.other_note(policy)?.is_none() {
            return Ok(None);
        }
        let _ = self.catch_up_catalog()?;
        self.other_note(policy)
    }

    fn other_note(&self, policy: &MatchPolicy) -> Result<Option<Note>, Error> {
        let (EvidenceMark(evidence), (catalog, kept)) = self.read_snapshot(|connection| {
            // A build with other versions projects the catalog first, which moves no
            // revision of it, and records its versions as it does.
            let catalog_and_kept: ([i64; 2], Option<String>) = connection.query_row(
                "SELECT catalog_revision,
                        coalesce((SELECT rev FROM library_setting WHERE key = ?1), 0),
                        (SELECT value_json FROM library_setting WHERE key = ?2)
                 FROM library_meta WHERE id = 1",
                [VERSIONS_SETTING, NOTE_SETTING],
                |row| Ok(([row.get(0)?, row.get(1)?], row.get(2)?)),
            )?;
            Ok((evidence_mark(connection)?, catalog_and_kept))
        })?;
        let program = env!("CARGO_PKG_VERSION");
        let policy = policy.recorded_version();
        let now = format!(
            "{{\"program\":\"{program}\",\"policy\":\"{policy}\",\
             \"catalog\":{catalog:?},\"evidence\":{evidence:?}}}"
        );
        Ok((kept.as_ref() != Some(&now)).then_some(Note(now)))
    }

    /// Keeps these disc sets, takes away those whose release a listener has refused
    /// since, and shows the catalog as all matches have it now. Says whether these put
    /// anything together or apart. Otherwise only `note` is kept, also where what is shown
    /// is not what the files say, which is for the next change of those. None is kept while
    /// the catalog is behind, nor for a library without files, where a look costs nothing.
    ///
    /// `note` is what [`Catalog::unreconciled`] gave before the sets were looked for.
    /// What was stored since then is left for the next time. So is all of it once
    /// [`Catalog::stop_resolving`] was called, with [`Error::WriterStopped`].
    pub fn reconcile(&self, found: Vec<StoredSet>, note: Note) -> Result<bool, Error> {
        let _ = self.catch_up_catalog()?;
        let policy = Policy::current();
        // A set that a person's word or edits leave without effect is not kept.
        let (found, parted, regroups, is_noted) =
            self.resolver.with_resident_unless_stopped(|resident| {
                let library = &resident.library;
                let shown = &resident.shown;
                let check = || self.resolver.check();
                let (on, regroups) = if resident.is_resolved {
                    // It shows already what would come of it.
                    let on = |item: &Item| {
                        let release = resident.canonical_release_of(item)?;
                        Some((item.id.raw(), Ref::Row(ReleaseKey::from_raw(release))))
                    };
                    (library.items.iter().filter_map(on).collect(), false)
                } else {
                    #[cfg(feature = "test-helpers")]
                    self.count_resolving_look();
                    let resolved = ritornel_domain::resolve_unless(library, &policy, &check)?;
                    let on = resolved_releases_by_item(&resolved, library);
                    let plan = Plan::new(resolved, library, shown, policy.version);
                    (on, plan.regroups())
                };
                let parted = library
                    .disc_sets
                    .iter()
                    .filter(|set| !is_one_release(set, &on));
                let parted: Vec<DiscSet> = parted.cloned().collect();
                let found = resident.effective_sets(found, &policy, &check)?;
                let is_behind = shown.projected_catalog_revision < shown.catalog_revision;
                let is_noted = !is_behind && !library.items.is_empty();
                Ok((found, parted, regroups, is_noted))
            })?;
        let (sets, gone) = self.read_snapshot(move |connection| {
            let stored = stored_sets(connection)?;
            let mut gone = sets_refused(connection, &stored)?;
            let is_parted = |set: &StoredSet| {
                let files: BTreeSet<i64> = set.files().collect();
                let mut discs = parted.iter().flat_map(|set| &set.discs);
                discs.any(|(_, of)| of.iter().any(|file| files.contains(&file.raw())))
            };
            gone.extend(
                stored
                    .iter()
                    .filter(|(_, set)| is_parted(set))
                    .map(|(row, _)| *row),
            );
            let stands = |set: &StoredSet| {
                let mut stored = stored.iter().filter(|(row, _)| !gone.contains(row));
                stored.any(|(_, of)| of == set)
            };
            let new: Vec<StoredSet> = found.into_iter().filter(|set| !stands(set)).collect();
            // A set that has more discs by now takes the place of the one before.
            let files: BTreeSet<i64> = new.iter().flat_map(StoredSet::files).collect();
            let replaced = stored.iter().filter(|(_, set)| {
                let mut of = set.files();
                of.any(|file| files.contains(&file))
            });
            let replaced = replaced.map(|(row, _)| *row);
            let gone: BTreeSet<i64> = gone.iter().copied().chain(replaced).collect();
            Ok((new, gone))
        })?;
        self.resolver.check()?;
        let is_settled = !regroups && sets.is_empty() && gone.is_empty();
        if is_settled && !is_noted {
            return Ok(false);
        }
        let scope = match is_settled {
            true => WriteScope::NonCatalog,
            false => WriteScope::CurationOnly,
        };
        let request = WriteRequest {
            method: "library.reconcile",
            command: None,
            client: None,
        };
        let scoped = request
            .scoped(scope, InvalidationSet::NONE)
            .search_when_marked();
        let written = self.write(scoped, move |write: &Write<'_>| {
            if is_settled {
                write.connection().execute(
                    "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, ?2, ?3)
                     ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json,
                                                     rev = excluded.rev",
                    (NOTE_SETTING, note.0, write.rev()),
                )?;
                return Ok(String::new());
            }
            for row in &gone {
                let (kind, nothing) = (DecisionKind::Withdraw, serde_json::Map::new());
                insert_row(write, None, kind, None, &nothing, Some(*row))?;
            }
            for set in &sets {
                insert_row(write, None, DecisionKind::DiscSet, None, set, None)?;
            }
            write.advance_catalog_revision();
            Ok(String::new())
        })?;
        if !is_settled {
            // What came of it is looked at the next time.
            self.wait_for_projection(written.catalog_revision);
        }
        Ok(!is_settled)
    }
}

/// The sets whose release, or the album of it, a listener refused for a release that
/// has files of theirs.
fn sets_refused(
    connection: &Connection,
    stored: &[(i64, StoredSet)],
) -> Result<BTreeSet<i64>, Error> {
    if stored.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut refused = BTreeSet::new();
    for (release, on) in by_hand(connection)? {
        let ids = on.refused();
        if ids.is_empty() {
            continue;
        }
        let files = crate::curation_store::files_of(connection, release)?;
        let is_refused = |(_, set): &&(i64, StoredSet)| {
            let of = [(RELEASE, &set.release), (RELEASE_GROUP, &set.album)];
            let mut of = of.iter().map(|(scheme, id)| Identifier::given(scheme, id));
            of.any(|id| ids.contains(&id)) && set.files().any(|file| files.contains(&file))
        };
        refused.extend(stored.iter().filter(is_refused).map(|(row, _)| *row));
    }
    Ok(refused)
}
