//! What the player reads from the library: a track's copies on this server,
//! what a track shows, and the tracks of an album or of a folder in the
//! order they are played. See "Copy selection" and "Queue and session" in
//! docs/internals/playback.md.
//!
//! The player reads it through [`Catalog`]: `library.db` itself on a hub,
//! and on a satellite the hub, through its link, with each copy pulled to
//! a file of the satellite's own before it plays.

use ritornel_domain::payload::lossless;
use ritornel_domain::selection::{self, Candidate};
use ritornel_domain::{AudioAssetKey, SourceItemKey};
use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Row};

use crate::playback::arriving::Arriving;
use crate::playback::renderer::FileFacts;
use crate::{Error, Id, LibraryStore};
#[cfg(feature = "transcode")]
use ritornel_transcode::{
    AudioAsset, Codec, Master, MasterChoice, Profile, SourceChoice, SourceCopy, choose_source,
};

/// What a track shows: the displayed fields of an appearance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDisplay {
    /// The appearance.
    pub appearance: Id,
    /// Its recording.
    pub recording: Option<Id>,
    /// Its release, unless it is a loose file.
    pub release: Option<Id>,
    /// The title.
    pub title: Option<String>,
    /// The artist credit, as one string.
    pub artist: Option<String>,
    /// The album's title.
    pub album: Option<String>,
    /// The disc number.
    pub disc: Option<i64>,
    /// The track number.
    pub track: Option<i64>,
    /// The length.
    pub duration_ms: Option<i64>,
    /// The cover of its release.
    pub art: Option<Id>,
    /// The listener's stars for its recording, 0 to 100.
    pub rating: Option<i64>,
    /// Whether its recording is loved.
    pub loved: bool,
    /// Its recording's canonical key, which what is said of it is read by.
    recording_key: Option<i64>,
}

impl TrackDisplay {
    /// An appearance that shows nothing yet: what a track read from
    /// elsewhere than this library starts from.
    pub fn new(appearance: Id) -> Self {
        Self {
            appearance,
            recording: None,
            release: None,
            title: None,
            artist: None,
            album: None,
            disc: None,
            track: None,
            duration_ms: None,
            art: None,
            rating: None,
            loved: false,
            recording_key: None,
        }
    }
}

/// What the player reads from the library. A hub reads `library.db`; a
/// satellite reads the hub.
pub trait Catalog: Send + Sync {
    /// What an appearance shows, followed through its redirect. `None` when
    /// there is no such appearance.
    fn track(&self, appearance: Id) -> Result<Option<TrackDisplay>, Error>;

    /// What each appearance shows, in the order given: `None` for one the
    /// library does not have.
    fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<TrackDisplay>>, Error>;

    /// The copies of an appearance that the server `server` can open, best
    /// first.
    fn copies(&self, appearance: Id, server: Id) -> Result<Vec<Copy>, Error>;

    /// A copy that opened could not be played on: its master is `source_item`
    /// at revision `revision_no`. Another is offered before it from now on,
    /// where there is one to choose.
    fn could_not_play(&self, _source_item: Id, _revision_no: i64) {}

    /// Discards the fetched file if the cache still holds that copy and its
    /// bytes could not be opened for playback.
    fn discard_fetched(&self, _copy: &Copy) {}

    /// The listener a new player plays for: the library's first.
    fn first_listener(&self) -> Result<Option<Id>, Error>;

    /// Which of `appearances` the library does not have, if any.
    fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, Error>;

    /// Reads again what is said of a track: after a rating is set.
    fn said_again(&self, track: &mut TrackDisplay) -> Result<(), Error>;

    /// The tracks of a release, in disc and track order. `None` when there
    /// is no such release.
    fn release_tracks(&self, release: Id) -> Result<Option<Vec<TrackDisplay>>, Error>;
}

impl Catalog for LibraryStore {
    fn track(&self, appearance: Id) -> Result<Option<TrackDisplay>, Error> {
        LibraryStore::track(self, appearance)
    }

    fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<TrackDisplay>>, Error> {
        LibraryStore::tracks(self, appearances)
    }

    fn copies(&self, appearance: Id, server: Id) -> Result<Vec<Copy>, Error> {
        LibraryStore::copies(self, appearance, server)
    }

    fn first_listener(&self) -> Result<Option<Id>, Error> {
        ritornel_store::LibraryStore::first_listener(self)
    }

    fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, Error> {
        LibraryStore::unknown_appearance(self, appearances)
    }

    fn said_again(&self, track: &mut TrackDisplay) -> Result<(), Error> {
        LibraryStore::said_again(self, track)
    }

    fn release_tracks(&self, release: Id) -> Result<Option<Vec<TrackDisplay>>, Error> {
        LibraryStore::release_tracks(self, release)
    }
}

/// One copy of a track this server can open: a master file, where it is
/// and what the listen names when it plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub(crate) source_item: Id,
    pub(crate) revision_no: i64,
    pub(crate) asset: Id,
    pub(crate) duration_ms: i64,
    pub(crate) location: Location,
    /// What the scan that read this revision recorded of the file.
    pub(crate) facts: FileFacts,
    /// How its audio is stored, as far as this server knows.
    pub(crate) audio: AudioFormat,
}

/// How a copy's audio is stored, as far as the library says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AudioFormat {
    pub(crate) sample_rate_hz: Option<u32>,
    pub(crate) bit_depth: Option<u32>,
    pub(crate) channels: Option<u32>,
}

/// How many channels a scan's name for them says.
fn channels_of(layout: &str) -> Option<u32> {
    match layout {
        "mono" => Some(1),
        "stereo" => Some(2),
        other => other.strip_suffix("ch")?.parse().ok(),
    }
}

/// Where a copy is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Location {
    /// In one of this server's roots.
    Root {
        /// The root's name, which this server's `server.db` maps to a
        /// folder.
        root: String,
        /// The path under the root.
        rel_path: String,
    },
    /// A file of this server's own: on a satellite, a master pulled from
    /// the hub.
    File(PathBuf),
    /// On its way to a file of this server's own, which it is to be kept at
    /// once it is whole.
    Arriving(PathBuf, Arc<Arriving>),
    /// Elsewhere: on a satellite, a master the hub has and this server has
    /// not pulled yet. It cannot be opened until it is fetched, which is
    /// done off the player ([`Player::wanted`](crate::playback::Player::wanted)).
    Elsewhere,
}

impl Copy {
    /// The master's source item.
    pub fn source_item(&self) -> Id {
        self.source_item
    }

    /// The revision of it the scan last read.
    pub fn revision_no(&self) -> i64 {
        self.revision_no
    }

    /// The audio asset it plays as.
    pub fn asset(&self) -> Id {
        self.asset
    }

    /// Its length as the library knows it: 0 when it does not.
    pub fn duration_ms(&self) -> i64 {
        self.duration_ms
    }

    /// What the scan recorded of the file, which it must still have to be
    /// played under that identity.
    pub fn facts(&self) -> FileFacts {
        self.facts
    }

    /// Where it is on this machine, given this server's roots by name:
    /// `None` for a root this server does not have, and for a path the
    /// scan would not open now, such as one a folder of which has been
    /// replaced by a link since it was read (`walk::confined`).
    pub fn path(&self, roots: &HashMap<String, PathBuf>) -> Option<PathBuf> {
        match &self.location {
            Location::Root { root, rel_path } => {
                let root = roots.get(root)?;
                crate::walk::confined(root, rel_path).then(|| crate::walk::under(root, rel_path))
            }
            Location::File(path) | Location::Arriving(path, _) => Some(path.clone()),
            Location::Elsewhere => None,
        }
    }

    /// Opens it, given this server's roots by name: a file in a root as the
    /// scan opens it, so that no folder below the root is followed if it has
    /// become a link, however that changes meanwhile. `None` for a root this
    /// server does not have, and for a copy that is elsewhere.
    pub fn open(&self, roots: &HashMap<String, PathBuf>) -> Option<std::io::Result<File>> {
        match &self.location {
            Location::Root { root, rel_path } => {
                Some(crate::walk::open_under(roots.get(root)?, rel_path))
            }
            Location::File(path) => Some(File::open(path)),
            Location::Arriving(..) | Location::Elsewhere => None,
        }
    }

    /// Whether it must be fetched before it can be opened.
    pub fn is_elsewhere(&self) -> bool {
        self.location == Location::Elsewhere
    }

    /// A copy of the master `source_item` at revision `revision_no`, which
    /// plays as the asset `asset`, kept at `path`. `facts` are the file's
    /// there, which the player checks before it plays it.
    pub fn fetched(
        source_item: Id,
        revision_no: i64,
        asset: Id,
        duration_ms: i64,
        path: PathBuf,
        facts: FileFacts,
    ) -> Self {
        Self {
            source_item,
            revision_no,
            asset,
            duration_ms,
            location: Location::File(path),
            facts,
            audio: AudioFormat::default(),
        }
    }

    /// The master on its way that this copy is read from, where it is.
    pub fn arriving(&self) -> Option<&Arc<Arriving>> {
        match &self.location {
            Location::Arriving(_, arriving) => Some(arriving),
            _ => None,
        }
    }

    /// As [`fetched`](Self::fetched), for a master still on its way that is to
    /// be kept at `path`.
    pub fn fetching(
        source_item: Id,
        revision_no: i64,
        asset: Id,
        duration_ms: i64,
        path: PathBuf,
        arriving: Arc<Arriving>,
    ) -> Self {
        Self {
            facts: FileFacts {
                size_bytes: arriving.size_bytes(),
                mtime_ms: 0,
            },
            location: Location::Arriving(path, arriving),
            ..Self::elsewhere(source_item, revision_no, asset, duration_ms)
        }
    }

    /// A copy of the master `source_item` at revision `revision_no`, which
    /// plays as the asset `asset`, that is not here yet and must be fetched
    /// before it plays.
    pub fn elsewhere(source_item: Id, revision_no: i64, asset: Id, duration_ms: i64) -> Self {
        Self {
            source_item,
            revision_no,
            asset,
            duration_ms,
            location: Location::Elsewhere,
            facts: FileFacts {
                size_bytes: 0,
                mtime_ms: 0,
            },
            audio: AudioFormat::default(),
        }
    }
}

const DISPLAY_COLUMNS: &str = "ta.public_uuid, r.public_uuid, rel.public_uuid, ta.display_title,
    ac.display_text, rel.display_title, ta.display_disc_number, ta.display_track_number,
    ta.display_duration_ms, pic.public_uuid, r.id";

const REACHED_TA_SQL: &str = "EXISTS (
    SELECT 1 FROM placement asg
    JOIN source_item si ON si.id = asg.source_item_id
    WHERE asg.track_id = ta.id
      AND si.item_kind = 'file'
      AND si.retired_at_ms IS NULL
)";

const DISPLAY_JOINS: &str = "FROM track ta
    LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
    JOIN recording r ON r.id = coalesce(sr.successor_id, ta.recording_id)
    LEFT JOIN release rel ON rel.id = ta.release_id
    LEFT JOIN image pic ON pic.id = rel.display_image_id
    LEFT JOIN artist_credit ac ON ac.id = ta.display_artist_credit_id";

/// A track as [`DISPLAY_COLUMNS`] reads it. What is said of it is read
/// after, by [`with_said`].
fn display(row: &Row<'_>) -> rusqlite::Result<TrackDisplay> {
    let id = |column: usize| -> rusqlite::Result<Option<Id>> {
        Ok(row.get::<_, Option<[u8; 16]>>(column)?.map(Id::from_bytes))
    };
    Ok(TrackDisplay {
        appearance: Id::from_bytes(row.get(0)?),
        recording: id(1)?,
        release: id(2)?,
        title: row.get(3)?,
        artist: row.get(4)?,
        album: row.get(5)?,
        disc: row.get(6)?,
        track: row.get(7)?,
        duration_ms: row.get(8)?,
        art: id(9)?,
        rating: None,
        loved: false,
        recording_key: row.get(10)?,
    })
}

/// Fills in what the listener has said of each track's recording.
fn with_said<'a>(
    connection: &Connection,
    tracks: impl IntoIterator<Item = &'a mut TrackDisplay>,
) -> Result<(), Error> {
    let tracks: Vec<&mut TrackDisplay> = tracks.into_iter().collect();
    let keys: Vec<i64> = tracks
        .iter()
        .filter_map(|track| track.recording_key)
        .collect();
    let said = ritornel_store::ratings::said(connection, &keys)?;
    for track in tracks {
        if let Some(found) = track.recording_key.and_then(|key| said.get(&key)) {
            track.rating = found.rating;
            track.loved = found.loved;
        }
    }
    Ok(())
}

/// What an appearance shows, followed through its redirect.
fn track(connection: &Connection, appearance: Id) -> Result<Option<TrackDisplay>, Error> {
    let mut found = connection
        .query_row(
            &format!(
                "SELECT {DISPLAY_COLUMNS} {DISPLAY_JOINS}
                 WHERE ta.id = (SELECT coalesce(s.successor_id, x.id) FROM track x
                                LEFT JOIN entity_successor s ON s.entity_id = x.id
                                WHERE x.public_uuid = ?1)"
            ),
            [appearance.as_bytes()],
            display,
        )
        .optional()?;
    with_said(connection, found.iter_mut())?;
    Ok(found)
}

/// Sorts tracks the way a person reads an album: by disc and track, with
/// what has no number after what has one, then by the order given.
fn album_order(tracks: &mut [(TrackDisplay, String)]) {
    tracks.sort_by(|(a, a_path), (b, b_path)| {
        let key = |track: &TrackDisplay| {
            (
                track.disc.is_none(),
                track.disc,
                track.track.is_none(),
                track.track,
            )
        };
        key(a).cmp(&key(b)).then_with(|| a_path.cmp(b_path))
    });
}

impl LibraryStore {
    /// What an appearance shows, followed through its redirect. `None` when
    /// there is no such appearance.
    pub fn track(&self, appearance: Id) -> Result<Option<TrackDisplay>, Error> {
        self.read(|connection| track(connection, appearance))
    }

    /// The picture an appearance's release shows, by its art ID, followed
    /// through the appearance's redirect.
    pub fn track_art(&self, appearance: Id) -> Result<Option<Id>, Error> {
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT p.public_uuid FROM track ta
                     JOIN release r ON r.id = ta.release_id
                     JOIN image p ON p.id = r.display_image_id
                     WHERE ta.id = (SELECT coalesce(s.successor_id, x.id) FROM track x
                                    LEFT JOIN entity_successor s ON s.entity_id = x.id
                                    WHERE x.public_uuid = ?1)",
                    [appearance.as_bytes()],
                    |row| row.get::<_, [u8; 16]>(0),
                )
                .optional()?
                .map(Id::from_bytes))
        })
    }

    /// What each appearance shows, in the order given: `None` for one the
    /// library does not have.
    pub fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<TrackDisplay>>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare_cached(&format!(
                "SELECT {DISPLAY_COLUMNS} {DISPLAY_JOINS}
                 WHERE ta.id = (SELECT coalesce(s.successor_id, x.id) FROM track x
                                LEFT JOIN entity_successor s ON s.entity_id = x.id
                                WHERE x.public_uuid = ?1)"
            ))?;
            let mut found = appearances
                .iter()
                .map(|appearance| {
                    statement
                        .query_row([appearance.as_bytes()], display)
                        .optional()
                })
                .collect::<Result<Vec<_>, _>>()?;
            with_said(connection, found.iter_mut().flatten())?;
            Ok(found)
        })
    }

    /// Which of `appearances` the library does not have, if any: a song
    /// no file reaches, through redirects, is not had.
    pub(crate) fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare_cached(&format!(
                "SELECT 1 FROM track x
                 LEFT JOIN entity_successor sx ON sx.entity_id = x.id
                 JOIN track ta ON ta.id = coalesce(sx.successor_id, x.id)
                 WHERE x.public_uuid = ?1 AND {REACHED_TA_SQL}"
            ))?;
            for appearance in appearances {
                if !statement.exists([appearance.as_bytes()])? {
                    return Ok(Some(*appearance));
                }
            }
            Ok(None)
        })
    }

    /// Reads again what is said of a track: after a rating is set.
    pub fn said_again(&self, track: &mut TrackDisplay) -> Result<(), Error> {
        self.read(|connection| with_said(connection, std::iter::once(track)))
    }

    /// The copies of an appearance on the server `server`, best first:
    /// every file bound to it, or to an appearance merged into it, that is
    /// in one of that server's roots and was found by the last scan.
    pub(crate) fn copies(&self, appearance: Id, server: Id) -> Result<Vec<Copy>, Error> {
        let ranked = self.ranked_copies(appearance, server)?;
        Ok(ranked.into_iter().map(|(_, copy)| copy).collect())
    }

    /// [`copies`](Self::copies), each with what it is ranked by.
    pub(crate) fn ranked_copies(
        &self,
        appearance: Id,
        server: Id,
    ) -> Result<Vec<(Candidate, Copy)>, Error> {
        let found: Vec<(Candidate, Copy)> = self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT si.id, si.public_uuid, sr.revision_no, aa.id, aa.public_uuid, aa.lossless,
                        aa.sample_rate_hz, aa.bit_depth, aa.bitrate_kbps, aa.duration_ms,
                        si.missing_since_ms IS NOT NULL, lr.name, si.provider_key,
                        si.size_bytes, si.mtime_ms, aa.channel_layout, aa.codec
                 FROM placement a
                 LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
                 JOIN source_item si ON si.id = a.source_item_id
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                 JOIN source src ON src.id = si.source_instance_id
                 JOIN source lr ON lr.id = src.root_id
                 JOIN server s ON s.id = lr.server_id
                 WHERE si.retired_at_ms IS NULL
                   AND si.item_kind = 'file'
                   AND lr.kind = 'master'
                   AND s.public_uuid = ?2
                   AND a.track_id IS NOT NULL
                   AND coalesce(sta.successor_id, a.track_id) = (
                     SELECT coalesce(sx.successor_id, x.id) FROM track x
                     LEFT JOIN entity_successor sx ON sx.entity_id = x.id
                     WHERE x.public_uuid = ?1)",
            )?;
            let rows = statement.query_map((appearance.as_bytes(), server.as_bytes()), |row| {
                let candidate = Candidate {
                    source_item: SourceItemKey::from_raw(row.get(0)?),
                    asset: AudioAssetKey::from_raw(row.get(3)?),
                    // By the codec as well: an asset scanned under an earlier
                    // rule keeps what that said of it.
                    lossless: row.get::<_, bool>(5)? && lossless(&row.get::<_, String>(16)?),
                    sample_rate_hz: row.get(6)?,
                    bit_depth: row.get(7)?,
                    bitrate_kbps: row.get(8)?,
                    missing: row.get(10)?,
                };
                Ok((
                    candidate,
                    Copy {
                        source_item: Id::from_bytes(row.get(1)?),
                        revision_no: row.get(2)?,
                        asset: Id::from_bytes(row.get(4)?),
                        duration_ms: row.get(9)?,
                        location: Location::Root {
                            root: row.get(11)?,
                            rel_path: row.get(12)?,
                        },
                        // An item the scan left without them matches no file.
                        facts: FileFacts {
                            size_bytes: row
                                .get::<_, Option<i64>>(13)?
                                .and_then(|size| u64::try_from(size).ok())
                                .unwrap_or(u64::MAX),
                            mtime_ms: row.get::<_, Option<i64>>(14)?.unwrap_or(i64::MIN),
                        },
                        audio: AudioFormat {
                            // 0 where the container does not say.
                            sample_rate_hz: u32::try_from(row.get::<_, i64>(6)?)
                                .ok()
                                .filter(|rate| *rate > 0),
                            bit_depth: row
                                .get::<_, Option<i64>>(7)?
                                .and_then(|bits| u32::try_from(bits).ok()),
                            channels: channels_of(&row.get::<_, String>(15)?),
                        },
                    },
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        let candidates: Vec<Candidate> = found
            .iter()
            .map(|(candidate, _)| candidate.clone())
            .collect();
        Ok(selection::select(&candidates)
            .into_iter()
            .filter_map(|chosen| {
                found
                    .iter()
                    .find(|(candidate, _)| candidate.source_item == chosen.source_item)
                    .cloned()
            })
            .collect())
    }

    /// The copy of an appearance on `server` to send in `profile`, by
    /// [`choose_source`], with what the scan recorded of it. A copy whose
    /// file is not there now is passed over, and no file is opened.
    #[cfg(feature = "transcode")]
    pub fn transcode_master(
        &self,
        appearance: Id,
        server: Id,
        roots: &HashMap<String, PathBuf>,
        profile: Profile,
        accepts: impl Fn(Codec) -> bool,
    ) -> Result<MasterChoice, Error> {
        let copies = self.ranked_copies(appearance, server)?;
        let mut found = Vec::new();
        for (candidate, copy) in copies {
            let Some(path) = copy.path(roots).filter(|path| path.is_file()) else {
                continue;
            };
            let asset = copy.asset();
            let item = copy.source_item();
            let revision = copy.revision_no();
            let (audio, codec, container, gain) = self.read(|db| {
                let (audio, codec) = db.query_row(
                    "SELECT hash_scheme, audio_hash, codec
                     FROM audio_asset WHERE public_uuid = ?1",
                    [asset.as_bytes()],
                    |row| {
                        Ok((
                            AudioAsset {
                                scheme: row.get(0)?,
                                hash: row.get::<_, [u8; 32]>(1)?.into(),
                            },
                            row.get::<_, String>(2)?,
                        ))
                    },
                )?;
                let (row, container): (i64, Option<String>) = db.query_row(
                    "SELECT si.id, sr.container
                     FROM source_item si
                     JOIN source_item_revision sr ON sr.source_item_id = si.id
                     WHERE si.public_uuid = ?1 AND sr.revision_no = ?2",
                    (item.as_bytes(), revision),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let gain = crate::replay_gain::of_revision(db, row, revision)?;
                Ok((audio, codec, container, gain))
            })?;
            found.push((
                candidate,
                codec,
                container,
                Master {
                    path,
                    asset: audio,
                    facts: copy.facts(),
                    gain,
                },
            ));
        }
        let copies: Vec<_> = found
            .iter()
            .map(|(candidate, codec, container, _)| SourceCopy {
                candidate,
                codec,
                container: container.as_deref(),
            })
            .collect();
        let master = |chosen: &Candidate| {
            found
                .iter()
                .find(|(candidate, ..)| candidate == chosen)
                .map(|(.., master)| master.clone())
                .ok_or(Error::Corrupt("a master was chosen from no copy"))
        };
        Ok(
            match choose_source(&copies, profile, accepts).map_err(Error::Io)? {
                SourceChoice::PassThrough(chosen, codec) => {
                    MasterChoice::PassThrough(master(chosen)?, codec)
                }
                SourceChoice::Encode(chosen) => MasterChoice::Encode(master(chosen)?),
                SourceChoice::Blocked(reason) => MasterChoice::Blocked(reason),
            },
        )
    }

    /// The tracks of a release, in disc and track order. `None` when there
    /// is no such release.
    pub fn release_tracks(&self, release: Id) -> Result<Option<Vec<TrackDisplay>>, Error> {
        self.read(|connection| {
            let canonical: Option<i64> = connection
                .query_row(
                    "SELECT coalesce(s.successor_id, r.id) FROM release r
                     LEFT JOIN entity_successor s ON s.entity_id = r.id
                     WHERE r.public_uuid = ?1",
                    [release.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(canonical) = canonical else {
                return Ok(None);
            };
            // Only the tracks a file reaches, as the album's page lists.
            let mut statement = connection.prepare(&format!(
                "SELECT {DISPLAY_COLUMNS} {DISPLAY_JOINS}
                 LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
                 WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)
                   AND coalesce(srel.successor_id, ta.release_id) = ?1
                   AND {REACHED_TA_SQL}"
            ))?;
            let mut tracks: Vec<(TrackDisplay, String)> = statement
                .query_map([canonical], display)?
                .map(|row| row.map(|track| (track, String::new())))
                .collect::<Result<_, _>>()?;
            with_said(connection, tracks.iter_mut().map(|(track, _)| track))?;
            album_order(&mut tracks);
            Ok(Some(tracks.into_iter().map(|(track, _)| track).collect()))
        })
    }

    /// The tracks of the files under `rel_prefix` in the root `root` of the
    /// server `server`, in the order they are played: album by album, each
    /// in disc and track order, the albums in the order of their files'
    /// paths, and a file of no album where its path puts it. A file with no
    /// binding yet is left out, and so is a second file of one track.
    pub fn folder_tracks(
        &self,
        root: &str,
        rel_prefix: &str,
        server: Id,
    ) -> Result<Vec<TrackDisplay>, Error> {
        let (root, prefix) = (root.to_owned(), rel_prefix.trim_matches('/').to_owned());
        self.read(|connection| {
            // The files under the prefix are a range of the live-path
            // index: the prefix and a slash, up to the prefix and the
            // character after the slash.
            let (from, to) = if prefix.is_empty() {
                (String::new(), "\u{10ffff}".to_owned())
            } else {
                (format!("{prefix}/"), format!("{prefix}0"))
            };
            let mut statement = connection.prepare(
                "SELECT ta.public_uuid, r.public_uuid, rel.public_uuid, ta.display_title,
                        ac.display_text, rel.display_title, ta.display_disc_number,
                        ta.display_track_number, ta.display_duration_ms, pic.public_uuid, r.id,
                        si.provider_key
                 FROM server s
                 JOIN source lr ON lr.server_id = s.id AND lr.name = ?1
                 JOIN source src ON src.root_id = lr.id
                 JOIN source_item si ON si.source_instance_id = src.id
                                    AND si.item_kind = 'file'
                                    AND si.retired_at_ms IS NULL
                 JOIN placement a ON a.source_item_id = si.id
                 LEFT JOIN entity_successor sq ON sq.entity_id = a.track_id
                 JOIN track ta ON ta.id = coalesce(sq.successor_id, a.track_id)
                 LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
                 JOIN recording r ON r.id = coalesce(sr.successor_id, ta.recording_id)
                 LEFT JOIN release rel ON rel.id = ta.release_id
                 LEFT JOIN image pic ON pic.id = rel.display_image_id
                 LEFT JOIN artist_credit ac ON ac.id = ta.display_artist_credit_id
                 WHERE s.public_uuid = ?2
                   AND (si.provider_key = ?3 OR (si.provider_key >= ?4 AND si.provider_key < ?5))",
            )?;
            let mut rows: Vec<(TrackDisplay, String)> = statement
                .query_map((&root, server.as_bytes(), &prefix, &from, &to), |row| {
                    Ok((display(row)?, row.get(11)?))
                })?
                .collect::<Result<_, _>>()?;
            with_said(connection, rows.iter_mut().map(|(track, _)| track))?;
            // Each release is placed where its first file is.
            let mut first_path: std::collections::HashMap<Option<Id>, String> =
                std::collections::HashMap::new();
            for (track, path) in &rows {
                let slot = first_path
                    .entry(track.release)
                    .or_insert_with(|| path.clone());
                if path < slot {
                    slot.clone_from(path);
                }
            }
            let mut seen = std::collections::HashSet::new();
            let mut tracks: Vec<(TrackDisplay, String)> = rows
                .into_iter()
                .filter(|(track, _)| seen.insert(track.appearance))
                .collect();
            tracks.sort_by(|(a, a_path), (b, b_path)| {
                let place = |track: &TrackDisplay, path: &String| match track.release {
                    Some(_) => first_path.get(&track.release).cloned().unwrap_or_default(),
                    None => path.clone(),
                };
                place(a, a_path).cmp(&place(b, b_path))
            });
            // Within each release, disc and track order.
            let mut ordered = Vec::with_capacity(tracks.len());
            let mut at = 0;
            while at < tracks.len() {
                let release = tracks.get(at).and_then(|(track, _)| track.release);
                let mut end = at + 1;
                while release.is_some()
                    && tracks
                        .get(end)
                        .is_some_and(|(track, _)| track.release == release)
                {
                    end += 1;
                }
                let mut group: Vec<(TrackDisplay, String)> =
                    tracks.get(at..end).map(<[_]>::to_vec).unwrap_or_default();
                album_order(&mut group);
                ordered.extend(group.into_iter().map(|(track, _)| track));
                at = end;
            }
            Ok(ordered)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    #[test]
    fn a_copy_under_a_folder_replaced_by_a_link_has_no_path_as_the_scan_has_none() {
        let scratch = Scratch::new();
        let root = scratch.path().join("music");
        let outside = scratch.path().join("outside");
        for folder in [root.join("Artist/Album"), outside.join("Album")] {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("01.flac"), b"not played here").unwrap();
        }
        let copy = Copy {
            source_item: Id::from_bytes([1; 16]),
            revision_no: 1,
            asset: Id::from_bytes([2; 16]),
            duration_ms: 0,
            location: Location::Root {
                root: "music".to_owned(),
                rel_path: "Artist/Album/01.flac".to_owned(),
            },
            audio: AudioFormat::default(),
            facts: FileFacts {
                size_bytes: 15,
                mtime_ms: 0,
            },
        };
        let roots = HashMap::from([("music".to_owned(), root.clone())]);
        let path = crate::walk::under(&root, "Artist/Album/01.flac");
        assert_eq!(copy.path(&roots), Some(path.clone()));
        assert_eq!(copy.path(&HashMap::new()), None);
        assert!(copy.open(&roots).unwrap().is_ok());
        assert!(copy.open(&HashMap::new()).is_none());

        // Its folder becomes a link to one outside the root: the same path
        // now reaches a file the scan never read, and is not played.
        std::fs::rename(root.join("Artist"), scratch.path().join("moved")).unwrap();
        crate::platform::link_folder(&outside, &root.join("Artist"));
        assert!(path.is_file());
        assert_eq!(copy.path(&roots), None);
        assert!(copy.open(&roots).unwrap().is_err());
    }
}
