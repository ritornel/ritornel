//! Shared invented album fixture and library catalog writer for tests across crates.

use ritornel_store::{Error, Id, LibraryStore, WriteRequest};
use ritornel_store::{InvalidationSet, WriteScope};

/// A track of the invented album: its title, its length and its file.
#[derive(Debug)]
pub struct Track {
    pub title: &'static str,
    pub length_ms: i64,
    pub file: &'static str,
}

pub const ALBUM: [Track; 4] = [
    Track {
        title: "Paper Kites",
        length_ms: 240_000,
        file: "Moss Arcade/Tin Weather/01.flac",
    },
    Track {
        title: "Lanternfish",
        length_ms: 300_000,
        file: "Moss Arcade/Tin Weather/02.flac",
    },
    Track {
        title: "Interlude",
        length_ms: 25_000,
        file: "Moss Arcade/Tin Weather/03.flac",
    },
    Track {
        title: "Salt Road",
        length_ms: 200_000,
        file: "Moss Arcade/Tin Weather/04.mp3",
    },
];

/// Writes an album straight into the library: a root on `server`, a folder
/// source, one recording, appearance, file, revision, asset and binding a
/// track. Returns the appearances and the source items.
pub fn try_catalog(
    library: &LibraryStore,
    server: Id,
    tracks: &[Track],
) -> Result<(Vec<Id>, Vec<i64>), Error> {
    let files: Vec<(String, String, i64)> = tracks
        .iter()
        .map(|track| {
            (
                track.title.to_owned(),
                track.file.to_owned(),
                track.length_ms,
            )
        })
        .collect();
    let request = WriteRequest {
        method: "test.catalog",
        command: None,
        client: None,
    };
    let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    let written = library.write(scoped, move |write| {
        let (connection, rev) = (write.connection(), write.rev());
        let new = || write.new_id().map(|id| id.as_bytes().to_vec());
        connection.execute(
            "INSERT INTO source (role, public_uuid, server_id, name, kind, created_at_ms, rev)
                 VALUES ('root', ?1, (SELECT id FROM server WHERE public_uuid = ?2),
                         'music', 'master', 0, ?3)",
            (new()?, server.as_bytes(), rev),
        )?;
        connection.execute(
            "INSERT INTO source (role, public_uuid, kind, name, root_id, created_at_ms, rev)
                 VALUES ('items', ?1, 'folder', 'music', 1, 0, ?2)",
            (new()?, rev),
        )?;
        let source = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO artist_credit (display_text, rev) VALUES ('Moss Arcade', ?1)",
            [rev],
        )?;
        let credit = connection.last_insert_rowid();
        let group_pid = new()?;
        connection.execute(
            "INSERT INTO entity (kind, public_uuid, rev) VALUES ('release_group', ?1, ?2)",
            (&group_pid, rev),
        )?;
        let group = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO release_group (id, public_uuid, rev) VALUES (?1, ?2, ?3)",
            (group, &group_pid, rev),
        )?;
        let release_pid = new()?;
        connection.execute(
            "INSERT INTO entity (kind, public_uuid, rev) VALUES ('release', ?1, ?2)",
            (&release_pid, rev),
        )?;
        let release = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO release
               (id, public_uuid, release_group_id, display_title, tile_key, listed,
                filed_artist, filed_title, plain_title, rev)
             VALUES (?1, ?2, ?3, 'Tin Weather', ?3, 1, 'Moss Arcade', 'Tin Weather',
                     'Tin Weather', ?4)",
            (release, &release_pid, group, rev),
        )?;
        let mut made = Vec::new();
        for (number, (title, file, length)) in files.iter().enumerate() {
            let number =
                i64::try_from(number).map_err(|_| Error::Invalid("track index overflow"))? + 1;
            let recording_pid = new()?;
            connection.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('recording', ?1, ?2)",
                (&recording_pid, rev),
            )?;
            let recording = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO recording
                       (id, public_uuid, display_title, display_artist_credit_id, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                (recording, &recording_pid, title, credit, rev),
            )?;
            let appearance_pid = new()?;
            connection.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('track', ?1, ?2)",
                (&appearance_pid, rev),
            )?;
            let appearance = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO track
                       (id, public_uuid, recording_id, release_id, display_title,
                        display_artist_credit_id, display_disc_number, display_track_number,
                        display_duration_ms, listed, filed_title, filed_album_artist,
                        album_title, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, 1, ?5, 'Moss Arcade',
                             'Tin Weather', ?9)",
                (
                    appearance,
                    &appearance_pid,
                    recording,
                    release,
                    title,
                    credit,
                    number,
                    length,
                    rev,
                ),
            )?;
            connection.execute(
                "INSERT INTO audio_asset
                       (public_uuid, hash_scheme, audio_hash, codec, sample_rate_hz,
                        channel_layout, bit_depth, lossless, duration_ms, rev)
                     VALUES (?1, 1, ?2, 'flac', 44100, 'stereo', 16, 1, ?3, ?4)",
                (new()?, new()?, length, rev),
            )?;
            let asset = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO source_item
                       (public_uuid, source_instance_id, item_kind, provider_key, size_bytes,
                        mtime_ms, first_seen_at_ms, rev)
                     VALUES (?1, ?2, 'file', ?3, 1000, 0, 0, ?4)",
                (new()?, source, file, rev),
            )?;
            let item = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO source_item_revision
                       (source_item_id, revision_no, payload_hash, payload_zstd, audio_asset_id,
                        observed_at_ms, rev)
                     VALUES (?1, 1, ?2, zstd_compress('{}'), ?3, 0, ?4)",
                (item, new()?, asset, rev),
            )?;
            let revision = connection.last_insert_rowid();
            connection.execute(
                "UPDATE source_item SET current_revision_id = ?2, current_recording_id = ?3
                     WHERE id = ?1",
                (item, revision, recording),
            )?;
            connection.execute(
                "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (?1, ?2, ?3, 'new', ?4)",
                (item, recording, appearance, rev),
            )?;
            made.push((
                Id::from_bytes(
                    <[u8; 16]>::try_from(appearance_pid)
                        .map_err(|_| Error::Corrupt("appearance UUID length"))?,
                ),
                item,
            ));
        }
        Ok(serde_json::to_string(
            &made
                .iter()
                .map(|(a, i)| (a.to_string(), *i))
                .collect::<Vec<_>>(),
        )?)
    })?;
    let made: Vec<(String, i64)> = serde_json::from_str(&written.result_json)?;
    made.into_iter()
        .map(|(appearance, item)| {
            Ok((
                appearance
                    .parse::<Id>()
                    .map_err(|_| Error::Corrupt("appearance UUID text"))?,
                item,
            ))
        })
        .collect::<Result<Vec<_>, Error>>()
        .map(|pairs| pairs.into_iter().unzip())
}
