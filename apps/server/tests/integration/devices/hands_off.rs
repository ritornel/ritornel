//! The listener's music root is only ever read. A root of real audio, a
//! picture, a CUE sheet, a rip log, an unrelated note and an empty folder is
//! scanned, corrected, backed up, exported and synced to a folder, and is then
//! exactly as it was: the same paths, kinds, sizes, permissions, modification
//! times and SHA-256 of every file.

use std::collections::BTreeMap;
use std::fs::Metadata;
use std::time::SystemTime;

use ritornel_client::contract::methods::{
    CurationApply, HistoryExport, LibraryEditMetadata, LibrarySetRating, OpsTable, ServerBackup,
    SourcesItems,
};
use ritornel_client::contract::{
    BackupParams, CurationApplyParams, EditMetadataParams, HistoryExportParams, KeepApartParams,
    MetadataField, MetadataTarget, OpsDb, OpsTableParams, RatingSetParams, SourcesItemsParams,
    TrackSummary,
};
use ritornel_engine::backup::sha256_file;
use serde_json::Value;

use super::*;

/// One path under the root as the snapshot sees it. Access times are left
/// out: reading a file may change them, and reading is allowed.
#[derive(Debug, PartialEq)]
struct Entry {
    kind: &'static str,
    len: u64,
    mode: u32,
    modified: SystemTime,
    sha256: Option<String>,
}

/// Every path under `root`, the root itself as `""`, with `/` between parts.
/// Symbolic links are seen as links and never followed.
fn snapshot(root: &Path) -> BTreeMap<String, Entry> {
    fn walk(root: &Path, at: &Path, found: &mut BTreeMap<String, Entry>) {
        let meta = std::fs::symlink_metadata(at).unwrap();
        let kind = match meta.file_type() {
            kind if kind.is_dir() => "dir",
            kind if kind.is_file() => "file",
            _ => "link",
        };
        let name = at.strip_prefix(root).unwrap().components();
        let name = name.map(|part| part.as_os_str().to_str().unwrap());
        let entry = Entry {
            kind,
            len: meta.len(),
            mode: mode(&meta),
            modified: meta.modified().unwrap(),
            sha256: (kind == "file").then(|| sha256_file(at).unwrap()),
        };
        found.insert(name.collect::<Vec<_>>().join("/"), entry);
        if kind == "dir" {
            for child in std::fs::read_dir(at).unwrap() {
                walk(root, &child.unwrap().path(), found);
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(root, root, &mut found);
    found
}

/// Each path added, removed or changed between two snapshots, with what it
/// was and what it is.
fn changes<'a>(
    was: &'a BTreeMap<String, Entry>,
    is: &'a BTreeMap<String, Entry>,
) -> Vec<(&'a str, Option<&'a Entry>, Option<&'a Entry>)> {
    let paths: std::collections::BTreeSet<&String> = was.keys().chain(is.keys()).collect();
    let pair = |path: &'a String| (path.as_str(), was.get(path), is.get(path));
    paths
        .into_iter()
        .map(pair)
        .filter(|(_, was, is)| was != is)
        .collect()
}

/// The permission bits on Unix; elsewhere, whether the path is read-only.
fn mode(meta: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        u32::from(meta.permissions().readonly())
    }
}

/// A picture of one pixel.
const COVER: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 144, 11, 232, 1, 0, 1, 138,
    0, 251, 147, 186, 122, 255, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

const CUE: &str = "REM DISCID 1E02A803\r\nPERFORMER \"Moss Arcade\"\r\nTITLE \"Tin Weather\"\r\n\
FILE \"01.mp3\" MP3\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\n";

const RIP_LOG: &str = "Exact Audio Copy V1.6 from 23. October 2020\r\n\r\n\
TOC of the extracted CD\r\n\r\n     Track |   Start  |  Length  | Start sector | End sector \r\n";

/// A root of two albums, in MP3 and FLAC, with what a rip leaves beside
/// them: a CUE sheet, a rip log in a folder of its own, a cover, a note and an
/// empty folder.
fn write_root(music: &Path) {
    write_album(music, "Moss Arcade");
    let album = music.join("Tin Weather");
    std::fs::write(album.join("cover.png"), COVER).unwrap();
    std::fs::write(album.join("Tin Weather.cue"), CUE).unwrap();
    std::fs::create_dir(album.join("Misc")).unwrap();
    std::fs::write(album.join("Misc/rip.log"), RIP_LOG).unwrap();
    let other = music.join("Night Drives");
    std::fs::create_dir_all(other.join("Scans")).unwrap();
    let fixture = Path::new("../../fixtures/audio");
    std::fs::copy(fixture.join("b.compilation.flac"), other.join("07.flac")).unwrap();
    std::fs::write(other.join("notes.txt"), "Bought at a stall, invented.\n").unwrap();
}

async fn items(rig: &Rig, folder: &str) -> Vec<TrackSummary> {
    let path = rig.music().join(folder).to_str().unwrap().to_owned();
    let params = SourcesItemsParams { path };
    rig.client
        .call::<SourcesItems>(&params)
        .await
        .unwrap()
        .tracks
}

async fn edit(rig: &Rig, target: MetadataTarget, field: MetadataField, value: &str) {
    let params = EditMetadataParams {
        command_id: key().into(),
        target,
        field,
        value: Some(value.to_owned()),
    };
    rig.client
        .call::<LibraryEditMetadata>(&params)
        .await
        .unwrap();
}

#[tokio::test]
async fn music_root_is_byte_identical_after_every_operation() {
    bounded(async {
        let outside = tempfile::Builder::new()
            .prefix("ritornel-hands-off-")
            .tempdir()
            .unwrap();
        let (backups, exports) = (
            outside.path().join("backups"),
            outside.path().join("exports"),
        );
        std::fs::create_dir(&backups).unwrap();
        std::fs::create_dir(&exports).unwrap();
        let run = Run {
            backup_dir: Some(backups.clone()),
            ..Run::default()
        };
        let mut before = None;
        let mut rig = Rig::with_music(run, None, |music| {
            write_root(music);
            before = Some(snapshot(music));
        })
        .await;
        let before = before.unwrap();
        assert_eq!(before.values().filter(|e| e.kind == "file").count(), 8);

        // The scan read the audio and kept the CUE sheet and the rip log.
        let tin = items(&rig, "Tin Weather").await;
        let night = items(&rig, "Night Drives").await;
        assert_eq!((tin.len(), night.len()), (3, 1));
        let sidecars = OpsTableParams {
            db: OpsDb::Library,
            table: "sidecar".to_owned(),
            offset: 0,
            limit: None,
            order: None,
            column: None,
            equals: None,
        };
        let sidecars = rig.client.call::<OpsTable>(&sidecars).await.unwrap();
        assert_eq!(sidecars.total, 2);

        // Corrections: the library's own values, a rating, and two albums
        // kept apart, then a rescan.
        let (track, release) = (tin[0].track_id, tin[0].release_id.unwrap());
        let track_target = MetadataTarget::Track { track_id: track };
        edit(&rig, track_target, MetadataField::Title, "Kites, Edited").await;
        let release_target = MetadataTarget::Release {
            release_id: release,
        };
        edit(&rig, release_target, MetadataField::Album, "Tin Edited").await;
        let recording_id = tin[1].recording_id.unwrap();
        let rating = RatingSetParams {
            command_id: key().into(),
            recording_id,
            rating: Some(80),
        };
        rig.client.call::<LibrarySetRating>(&rating).await.unwrap();
        let apart = CurationApplyParams::KeepApart(KeepApartParams {
            command_id: key().into(),
            artist_ids: Vec::new(),
            release_ids: vec![release, night[0].release_id.unwrap()],
        });
        rig.client.call::<CurationApply>(&apart).await.unwrap();
        rig.scan().await;
        assert_eq!(
            items(&rig, "Tin Weather").await[0].title.as_deref(),
            Some("Kites, Edited")
        );

        // An online backup and an export, each into a folder of its own.
        let backed_up = loop {
            let ask = BackupParams {
                command_id: key().into(),
            };
            match rig.client.call::<ServerBackup>(&ask).await {
                Ok(done) => break done,
                Err(ritornel_client::Error::Call(rpc))
                    if rpc.data.details.get("reason").and_then(Value::as_str)
                        == Some("library_settling") =>
                {
                    tick().await;
                }
                Err(other) => panic!("unexpected backup error: {other:?}"),
            }
        };
        assert!(Path::new(&backed_up.backup.path.unwrap()).starts_with(&backups));
        let export = HistoryExportParams {
            command_id: key().into(),
            folder: exports.to_str().unwrap().to_owned(),
        };
        let exported = rig.client.call::<HistoryExport>(&export).await.unwrap();
        assert!(exported.ratings >= 1);

        // A folder sync, whose copies carry the edits the masters do not.
        let (_, car) = rig.set_up("car").await;
        let copied = names(&car);
        assert_eq!(copied.len(), 4);
        assert!(copied.iter().any(|name| name.contains("Kites, Edited")));
        rig.stop().await;

        let after = snapshot(&rig.music());
        let changed = changes(&before, &after);
        assert!(changed.is_empty(), "the music root changed: {changed:#?}");

        // A byte changed under the same size and time is seen, and only it.
        let name = "Tin Weather/01.mp3";
        let master = rig.music().join(name);
        let mut bytes = std::fs::read(&master).unwrap();
        let last = bytes.last_mut().unwrap();
        *last = !*last;
        std::fs::write(&master, bytes).unwrap();
        let file = std::fs::File::options().write(true).open(&master).unwrap();
        file.set_modified(before[name].modified).unwrap();
        drop(file);
        let after = snapshot(&rig.music());
        let changed: Vec<_> = changes(&before, &after).into_iter().map(|c| c.0).collect();
        assert_eq!(changed, [name]);
        let (was, is) = (&before[name], &after[name]);
        assert_eq!((was.len, was.modified), (is.len, is.modified));
        assert_ne!(was.sha256, is.sha256);
    })
    .await;
}
