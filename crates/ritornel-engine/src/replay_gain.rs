//! The ReplayGain of each file, read from the tags its scan kept, so that
//! nothing that only asks what a file's tags would be opens the file. See
//! "ReplayGain" in docs/internals/transcoding.md.

use ritornel_domain::payload::Tag;
use rusqlite::{Connection, OptionalExtension, Row};

use crate::library_store::Write;
use crate::playback::audio::decode::{GainTag, GainTags, gain_number};
use crate::{Error, Id, LibraryStore, WriteRequest};

/// The method the one-time pass over files scanned before this is stored
/// under.
const METHOD: &str = "scan.replayGain";

/// How many revisions one write of the pass reads: few enough that another
/// write waits only a moment.
const REVISIONS_PER_WRITE: i64 = 2_000;

/// What tells the files whose ReplayGain has not been read.
const NOT_READ: &str = "FROM source_item si
     JOIN source_item_revision sr ON sr.id = si.current_revision_id
     WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM revision_replay_gain rg WHERE rg.revision_id = sr.id)";

/// The blocks of tags that come after the audio. What comes before it is
/// taken first, as the decoder takes it.
const TRAILING: [&str; 2] = ["apev2", "id3v1"];

/// What a stored payload says of its tags: the rest of it is not read.
#[derive(serde::Deserialize)]
struct StoredTags {
    #[serde(default)]
    tags: Vec<Tag>,
}

/// What a tag is called, whichever container it is in: a Vorbis comment's
/// or an APE item's key, a `TXXX` frame's description, or the name of a
/// freeform MP4 atom.
fn name(tag: &Tag) -> String {
    let name = tag.sub.as_deref().unwrap_or(&tag.key).to_ascii_lowercase();
    let name = name.strip_prefix("----:").unwrap_or(&name);
    name.strip_prefix("com.apple.itunes:")
        .unwrap_or(name)
        .to_owned()
}

/// The ReplayGain tags among those a scan read: what the decoder finds in
/// the file itself.
fn of_tags(tags: &[Tag]) -> GainTags {
    let mut blocks: Vec<(&str, GainTags)> = Vec::new();
    for tag in tags {
        let block = tag.block.as_deref().unwrap_or_default();
        let at = blocks
            .iter()
            .position(|(name, _)| *name == block)
            .unwrap_or_else(|| {
                blocks.push((block, GainTags::default()));
                blocks.len() - 1
            });
        let Some((_, found)) = blocks.get_mut(at) else {
            continue;
        };
        let slot = match name(tag).as_str() {
            "replaygain_track_gain" => &mut found.track.gain_db,
            "replaygain_track_peak" => &mut found.track.peak,
            "replaygain_album_gain" => &mut found.album.gain_db,
            "replaygain_album_peak" => &mut found.album.peak,
            _ => continue,
        };
        *slot = slot.or_else(|| tag.values.first().and_then(|value| gain_number(value)));
    }
    blocks.sort_by_key(|(block, _)| TRAILING.contains(block));
    blocks
        .into_iter()
        .fold(GainTags::default(), |tags, (_, found)| tags.or(found))
}

/// Keeps a revision's ReplayGain, unless it is kept already.
pub(crate) fn keep(write: &Write<'_>, revision: i64, tags: &[Tag]) -> Result<(), Error> {
    let kept = |number: Option<f32>| number.map(f64::from);
    let tags = of_tags(tags);
    write
        .connection()
        .prepare_cached(
            "INSERT INTO revision_replay_gain
               (revision_id, track_gain_db, track_peak, album_gain_db, album_peak, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (revision_id) DO NOTHING",
        )?
        .execute((
            revision,
            kept(tags.track.gain_db),
            kept(tags.track.peak),
            kept(tags.album.gain_db),
            kept(tags.album.peak),
            write.rev(),
        ))?;
    Ok(())
}

/// The four columns of `revision_replay_gain`, from the one at `first`.
pub(crate) fn columns(row: &Row<'_>, first: usize) -> rusqlite::Result<GainTags> {
    let number = |at: usize| -> rusqlite::Result<Option<f32>> {
        Ok(row.get::<_, Option<f64>>(first + at)?.map(|n| n as f32))
    };
    Ok(GainTags {
        track: GainTag {
            gain_db: number(0)?,
            peak: number(1)?,
        },
        album: GainTag {
            gain_db: number(2)?,
            peak: number(3)?,
        },
    })
}

/// A revision's ReplayGain. `None` when it has not been read, which is not
/// the same as a file that has none.
pub(crate) fn of_revision(
    connection: &Connection,
    item: i64,
    revision_no: i64,
) -> Result<Option<GainTags>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT rg.track_gain_db, rg.track_peak, rg.album_gain_db, rg.album_peak
             FROM revision_replay_gain rg
             JOIN source_item_revision sr ON sr.id = rg.revision_id
             WHERE sr.source_item_id = ?1 AND sr.revision_no = ?2",
        )?
        .query_row((item, revision_no), |row| columns(row, 0))
        .optional()?)
}

impl LibraryStore {
    /// How many files have ReplayGain that has not been read. It is 0 once
    /// the pass over files scanned before has been made, and no device is
    /// set up until it is.
    pub fn replay_gain_unread(&self) -> Result<u64, Error> {
        self.read(|connection| {
            let count: i64 =
                connection
                    .query_row(&format!("SELECT count(*) {NOT_READ}"), [], |row| row.get(0))?;
            Ok(u64::try_from(count).unwrap_or(0))
        })
    }

    /// Reads the ReplayGain of every file scanned before it was kept, from
    /// the tags each scan stored: no file is opened, so one that is away now
    /// is read too. It returns how many it read. Each write is whole, and
    /// the next call takes up what a stop left.
    pub fn read_replay_gain(&self) -> Result<u64, Error> {
        let mut read = 0;
        loop {
            let revisions: Vec<i64> = self.read(|connection| {
                let mut statement =
                    connection.prepare(&format!("SELECT DISTINCT sr.id {NOT_READ} LIMIT ?1"))?;
                let rows = statement.query_map([REVISIONS_PER_WRITE], |row| row.get(0))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })?;
            if revisions.is_empty() {
                return Ok(read);
            }
            read += revisions.len() as u64;
            let request = WriteRequest {
                method: METHOD,
                command: None,
                client: None,
            };
            self.write(request, move |write| {
                let mut payload = write
                    .connection()
                    .prepare("SELECT payload_json FROM source_item_revision WHERE id = ?1")?;
                for revision in revisions {
                    let json: String = payload.query_row([revision], |row| row.get(0))?;
                    let stored: StoredTags = serde_json::from_str(&json)?;
                    keep(write, revision, &stored.tags)?;
                }
                Ok(String::new())
            })?;
        }
    }

    /// The ReplayGain of one revision of a file, by the item's public ID.
    /// `None` when it has not been read.
    pub fn replay_gain(&self, item: Id, revision_no: i64) -> Result<Option<GainTags>, Error> {
        self.read(|connection| {
            let row: Option<i64> = connection
                .query_row(
                    "SELECT id FROM source_item WHERE public_id = ?1",
                    [item.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?;
            match row {
                Some(row) => of_revision(connection, row, revision_no),
                None => Ok(None),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use lofty::config::WriteOptions;
    use lofty::prelude::{ItemKey, TagExt, TaggedFileExt};
    use lofty::tag::{Tag as Written, TagType};

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock, Scratch};
    use crate::transcode::Pcm;

    fn scanned(root: &Path, name: &str) -> GainTags {
        let payload = crate::media::read_file(root, name, 0, 0, Vec::new());
        assert!(payload.error.is_none(), "{name}: {:?}", payload.error);
        of_tags(&payload.tags)
    }

    fn decoded(path: &Path) -> GainTags {
        Pcm::open(path, None).unwrap().gain_tags()
    }

    /// Writes one gain and one peak for the track and for the album.
    fn tag(path: &Path, kind: TagType, album_gain: &str) {
        let mut tag = lofty::read_from_path(path)
            .unwrap()
            .tag(kind)
            .cloned()
            .unwrap_or_else(|| Written::new(kind));
        for (key, value) in [
            (ItemKey::ReplayGainTrackGain, "-8.25 dB"),
            (ItemKey::ReplayGainTrackPeak, "0.75"),
            (ItemKey::ReplayGainAlbumGain, album_gain),
            (ItemKey::ReplayGainAlbumPeak, "1.0"),
        ] {
            tag.insert_text(key, value.to_owned());
        }
        tag.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn what_a_scan_kept_says_what_the_decoder_reads_in_every_format() {
        let fixtures = crate::media_fixtures::fixtures();
        for name in ["a.flac", "a.mp3", "a.wav", "rg.flac", "rg.mp3"] {
            assert_eq!(
                scanned(&fixtures, name),
                decoded(&fixtures.join(name)),
                "{name}"
            );
        }
        assert_eq!(scanned(&fixtures, "a.flac"), GainTags::default());
        assert!(scanned(&fixtures, "rg.flac").track.gain_db.is_some());

        let scratch = Scratch::new();
        let root = scratch.path();
        for (name, kinds) in [
            ("a.flac", &[TagType::VorbisComments][..]),
            ("a.ogg", &[TagType::VorbisComments]),
            ("a.mp3", &[TagType::Id3v2]),
            ("a.m4a", &[TagType::Mp4Ilst]),
            ("a.alac.m4a", &[TagType::Mp4Ilst]),
            // A tag before the audio wins over one after it, whichever the
            // reader comes to first.
            ("a.mp3", &[TagType::Ape]),
            ("a.mp3", &[TagType::Ape, TagType::Id3v2]),
        ] {
            let path = root.join(name);
            std::fs::copy(fixtures.join(name), &path).unwrap();
            for (at, kind) in kinds.iter().enumerate() {
                tag(&path, *kind, &format!("-{at}.5 dB"));
            }
            let found = scanned(root, name);
            assert_eq!(found, decoded(&path), "{name} {kinds:?}");
            let last = kinds.len() - 1;
            assert_eq!(
                found,
                GainTags {
                    track: GainTag {
                        gain_db: Some(-8.25),
                        peak: Some(0.75),
                    },
                    album: GainTag {
                        gain_db: Some(-(last as f32) - 0.5),
                        peak: Some(1.0),
                    },
                },
                "{name} {kinds:?}"
            );
        }
    }

    fn written(block: &str, key: &str, value: &str) -> Tag {
        Tag {
            key: key.to_owned(),
            block: Some(block.to_owned()),
            sub: None,
            values: vec![value.to_owned()],
            binary_len: None,
        }
    }

    #[test]
    fn a_peak_with_no_gain_is_kept_and_never_paired_with_another_blocks_gain() {
        let peak = written("id3v2", "REPLAYGAIN_TRACK_PEAK", "0.75");
        // A later block that says nothing of it takes nothing away.
        for other in ["id3v1", "apev2"] {
            let alone = of_tags(&[peak.clone(), written(other, "GENRE", "Folk")]);
            assert_eq!(
                alone.track,
                GainTag {
                    gain_db: None,
                    peak: Some(0.75),
                }
            );
        }
        // A block with a gain is taken whole, its peak or its lack of one.
        let gain = written("apev2", "REPLAYGAIN_TRACK_GAIN", "-3 dB");
        for tags in [[peak.clone(), gain.clone()], [gain, peak]] {
            assert_eq!(
                of_tags(&tags).track,
                GainTag {
                    gain_db: Some(-3.0),
                    peak: None,
                }
            );
        }
    }

    #[test]
    fn what_is_no_number_does_not_stand_in_the_way_of_one_that_is() {
        for corrupt in ["NaN", "inf", "-inf dB", "1e39", "loud"] {
            assert_eq!(gain_number(corrupt), None, "{corrupt}");
            let tags = [
                written("flac", "REPLAYGAIN_TRACK_GAIN", corrupt),
                written("flac", "REPLAYGAIN_TRACK_GAIN", "-5.5 dB"),
                written("id3v2", "REPLAYGAIN_ALBUM_GAIN", corrupt),
                written("apev2", "REPLAYGAIN_ALBUM_GAIN", "-4 dB"),
            ];
            let found = of_tags(&tags);
            assert_eq!(found.track.gain_db, Some(-5.5), "{corrupt}");
            assert_eq!(found.album.gain_db, Some(-4.0), "{corrupt}");
        }
    }

    #[test]
    fn a_library_at_schema_eleven_is_read_once_and_a_file_without_gain_is_not_one_unread() {
        let scratch = Scratch::new();
        let path = scratch.path().join("library.db");
        {
            let mut connection = Connection::open(&path).unwrap();
            crate::testing::library_at_schema_eleven(&mut connection);
        }
        let store = LibraryStore::open(
            &path,
            Id::from_bytes([0x01; 16]),
            Arc::new(FixedClock::at(1_794_790_000_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        assert_eq!(
            store.migrations_applied(),
            crate::migrate::LIBRARY.len() - 11
        );
        let (tagged, plain) = (Id::from_bytes([0x9b; 16]), Id::from_bytes([0x9c; 16]));
        // The two files of the first dump, and this one's two that are live.
        assert_eq!(store.replay_gain_unread().unwrap(), 4);
        assert_eq!(store.replay_gain(tagged, 2).unwrap(), None);

        // No file is there to open: it is read from what the scans stored.
        assert_eq!(store.read_replay_gain().unwrap(), 4);
        assert_eq!(store.replay_gain_unread().unwrap(), 0);
        assert_eq!(
            store.replay_gain(tagged, 2).unwrap(),
            Some(GainTags {
                track: GainTag {
                    gain_db: Some(-7.5),
                    peak: Some(0.5),
                },
                album: GainTag {
                    gain_db: Some(-6.25),
                    peak: Some(1.0),
                },
            })
        );
        // A revision that is not the file's current one is left.
        assert_eq!(store.replay_gain(tagged, 1).unwrap(), None);
        assert_eq!(
            store.replay_gain(plain, 1).unwrap(),
            Some(GainTags::default())
        );

        let revision = store.meta().unwrap().revision;
        assert_eq!(store.read_replay_gain().unwrap(), 0);
        assert_eq!(store.meta().unwrap().revision, revision);
    }
}
