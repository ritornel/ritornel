//! What the app remembers on this computer between runs: which wall and
//! which order the Library shows, whether the large letters stand beside the
//! walls, the section Settings was last left on, the place the music was
//! sent to, and how the bar shows volume. It is the app's own,
//! not the server's, and lives in the system's place for an app's settings.
//! Remembering is a convenience: a file that cannot be read or written is
//! the defaults.
//!
//! How the app looks (`Looks`) is also held for the app's life as a global,
//! so that a change made in Settings is followed at once in the main window.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use gpui::{App, Global};

use crate::places::VolumeControl;
use serde_json::{Value, json};

/// What is remembered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remembered {
    /// "artists", "albums" or "songs".
    pub wall: String,
    /// The Albums wall's order: "artist", "title", "year" or "added".
    pub albums_sort: String,
    /// Songs keep a separate order by title, album or play count.
    pub songs_sort: String,
    /// Layout IDs keyed by collection, independent of menu labels.
    pub layouts: std::collections::BTreeMap<String, String>,
    /// Whether the large letters stand in their lane beside the walls.
    pub letters: bool,
    /// The section Settings was last left on: "library", "appearance",
    /// "lastfm" or "about".
    pub settings_section: String,
    /// The place the music was last sent to, other than this computer, by
    /// its ID in `players.list`. A restart goes back to it only if it is
    /// still playing (`places.rs`).
    pub play_on: Option<String>,
    /// When the bar shows a volume slider: "remote", "always" or "never",
    /// as Settings › Appearance chooses.
    pub volume_control: String,
    /// Whether the macOS Dock icon shows the current album cover while a song
    /// plays or is paused. Off by default.
    pub dock_cover: bool,
}

impl Default for Remembered {
    fn default() -> Self {
        Self {
            wall: "artists".to_owned(),
            albums_sort: "artist".to_owned(),
            songs_sort: "title".to_owned(),
            layouts: Default::default(),
            letters: true,
            settings_section: "library".to_owned(),
            play_on: None,
            volume_control: "remote".to_owned(),
            dock_cover: false,
        }
    }
}

/// Where it is kept; in tests, nowhere, so that a test never reads what
/// this computer remembers.
fn path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(
        crate::platform::settings_dir()?
            .join("dev.ritornel.desktop-gpui")
            .join("remembered.json"),
    )
}

pub(crate) fn load() -> Remembered {
    path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map_or_else(Remembered::default, |read| read_from(&read))
}

/// What a file says is remembered: what it does not say, or says wrongly,
/// is the default.
fn read_from(read: &Value) -> Remembered {
    let mut remembered = Remembered::default();
    if let Some(wall @ ("albums" | "songs")) = read.get("wall").and_then(Value::as_str) {
        remembered.wall = wall.to_owned();
    }
    if let Some(sort) = read
        .get("albumsSort")
        .and_then(Value::as_str)
        .filter(|sort| ["artist", "title", "year", "added", "plays"].contains(sort))
    {
        remembered.albums_sort = sort.to_owned();
    }
    if let Some(sort @ ("album" | "title" | "plays")) =
        read.get("songsSort").and_then(Value::as_str)
    {
        remembered.songs_sort = sort.to_owned();
    }
    if let Some(layouts) = read.get("layouts").and_then(Value::as_object) {
        for (kind, style) in layouts {
            if let Some(label) = style.as_str() {
                remembered.layouts.insert(kind.clone(), label.into());
            }
        }
    }
    if let Some(letters) = read.get("letters").and_then(Value::as_bool) {
        remembered.letters = letters;
    }
    if let Some(section) = read
        .get("settingsSection")
        .and_then(Value::as_str)
        .filter(|section| ["library", "appearance", "lastfm", "about"].contains(section))
    {
        remembered.settings_section = section.to_owned();
    }
    remembered.play_on = read
        .get("playOn")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(control) = read
        .get("volumeControl")
        .and_then(Value::as_str)
        .filter(|control| ["remote", "always", "never"].contains(control))
    {
        remembered.volume_control = control.to_owned();
    }
    if let Some(dock_cover) = read.get("dockCover").and_then(Value::as_bool) {
        remembered.dock_cover = dock_cover;
    }
    remembered
}

pub(crate) fn save(remembered: &Remembered) {
    let Some(path) = path() else { return };
    let _ = save_to(&path, remembered);
}

fn save_to(path: &Path, remembered: &Remembered) -> io::Result<()> {
    let bytes = serde_json::to_vec(&written(remembered))?;
    replace(path, |file| file.write_all(&bytes))
}

fn replace(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    write(temp.as_file_mut())?;
    temp.persist(path)?;
    Ok(())
}

/// What the file says.
fn written(remembered: &Remembered) -> Value {
    json!({
        "wall": remembered.wall,
        "albumsSort": remembered.albums_sort,
        "songsSort": remembered.songs_sort,
        "layouts": remembered.layouts,
        "letters": remembered.letters,
        "settingsSection": remembered.settings_section,
        "playOn": remembered.play_on,
        "volumeControl": remembered.volume_control,
        "dockCover": remembered.dock_cover,
    })
}

/// How the app looks on this computer, as chosen in Settings › Appearance:
/// for the app's life, read from what is remembered when it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Looks {
    /// Whether the walls under letters have the large letter beside them.
    pub letters: bool,
    /// When the player bar shows a volume slider.
    pub volume: VolumeControl,
    /// Whether the macOS Dock icon shows the playing album's cover.
    pub dock_cover: bool,
}

impl Looks {
    /// What is remembered, or the defaults.
    pub(crate) fn remembered() -> Self {
        let remembered = load();
        Self {
            letters: remembered.letters,
            volume: VolumeControl::named(&remembered.volume_control),
            dock_cover: remembered.dock_cover,
        }
    }
}

impl Global for Looks {}

/// What the app looks like now.
pub(crate) fn looks(cx: &App) -> Looks {
    cx.try_global::<Looks>().copied().unwrap_or(Looks {
        letters: true,
        volume: VolumeControl::Remote,
        dock_cover: false,
    })
}

/// Turns the large letters on or off: remembered, and followed at once by
/// whatever observes the looks.
pub(crate) fn set_letters(on: bool, cx: &mut App) {
    cx.set_global(Looks {
        letters: on,
        ..looks(cx)
    });
    let mut remembered = load();
    remembered.letters = on;
    save(&remembered);
}

/// Sets when the player bar shows a volume slider: remembered, and
/// followed at once by the bar.
pub(crate) fn set_volume_control(volume: VolumeControl, cx: &mut App) {
    cx.set_global(Looks {
        volume,
        ..looks(cx)
    });
    let mut remembered = load();
    remembered.volume_control = volume.name().to_owned();
    save(&remembered);
}

/// Turns the album-cover Dock icon on or off: remembered, and followed at once
/// by the Dock controller.
pub(crate) fn set_dock_cover(on: bool, cx: &mut App) {
    cx.set_global(Looks {
        dock_cover: on,
        ..looks(cx)
    });
    let mut remembered = load();
    remembered.dock_cover = on;
    save(&remembered);
}

/// Remembers the place the music was sent to, or that it is on this
/// computer again.
pub(crate) fn set_play_on(place: Option<String>) {
    let mut remembered = load();
    if remembered.play_on != place {
        remembered.play_on = place;
        save(&remembered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwrite_publishes_only_the_complete_state() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("remembered.json");
        let old = br#"{"wall":"artists"}"#;
        replace(&path, |file| file.write_all(old))?;
        replace(&path, |file| {
            file.write_all(br#"{"wall":"#)?;
            assert_eq!(std::fs::read(&path)?, old);
            file.write_all(br#""albums"}"#)
        })?;
        assert_eq!(std::fs::read(&path)?, br#"{"wall":"albums"}"#);
        assert_eq!(std::fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn failed_write_keeps_previous_state() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("remembered.json");
        let old = br#"{"wall":"artists"}"#;
        std::fs::write(&path, old)?;
        assert!(
            replace(&path, |file| {
                file.write_all(b"{")?;
                Err(io::ErrorKind::PermissionDenied.into())
            })
            .is_err()
        );
        assert_eq!(std::fs::read(&path)?, old);
        assert_eq!(std::fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn failed_rename_cleans_up_staged_file() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("remembered.json");
        let old = br#"{"wall":"artists"}"#;
        std::fs::write(&path, old)?;
        // Unix rename requires a directory when the destination ends with '/'.
        #[cfg(unix)]
        let target = path.join("");
        // On Windows, an open handle without FILE_SHARE_DELETE vetoes replacement.
        #[cfg(windows)]
        let (_held, target) = {
            use std::os::windows::fs::OpenOptionsExt;
            (
                File::options().read(true).share_mode(1).open(&path)?,
                path.clone(),
            )
        };
        assert!(replace(&target, |file| file.write_all(b"{}")).is_err());
        assert_eq!(std::fs::read(&path)?, old);
        assert_eq!(std::fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn collection_layouts_survive_restart() {
        let mut remembered = Remembered::default();
        remembered
            .layouts
            .insert("artists".into(), "compactGrid".into());
        remembered.layouts.insert("albums".into(), "list".into());
        assert_eq!(read_from(&written(&remembered)), remembered);
    }

    #[test]
    fn the_volume_control_and_the_place_played_on_are_kept_and_read_back() {
        let remembered = Remembered {
            play_on: Some("0193f2c4-0000-7000-8000-000000000001".to_owned()),
            volume_control: VolumeControl::Always.name().to_owned(),
            ..Remembered::default()
        };
        assert_eq!(read_from(&written(&remembered)), remembered);
        // An unknown control is the default, and none is `remote`.
        let odd = json!({ "volumeControl": "loud" });
        assert_eq!(read_from(&odd).volume_control, "remote");
        assert_eq!(read_from(&json!({})), Remembered::default());
    }

    #[test]
    fn save_to_writes_remembered_state_atomically() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("remembered.json");
        let mut remembered = Remembered {
            wall: "albums".to_owned(),
            albums_sort: "year".to_owned(),
            songs_sort: "plays".to_owned(),
            letters: false,
            settings_section: "appearance".to_owned(),
            play_on: Some("0193f2c4-0000-7000-8000-000000000001".to_owned()),
            volume_control: VolumeControl::Always.name().to_owned(),
            ..Remembered::default()
        };
        remembered.layouts.insert("albums".into(), "list".into());
        save_to(&path, &remembered)?;
        let raw = std::fs::read(&path)?;
        let parsed: Value = serde_json::from_slice(&raw)?;
        assert_eq!(read_from(&parsed), remembered);
        assert_eq!(std::fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn dock_cover_defaults_off_and_round_trips() {
        assert!(!Remembered::default().dock_cover);
        let enabled = Remembered {
            dock_cover: true,
            ..Remembered::default()
        };
        assert_eq!(read_from(&written(&enabled)), enabled);
        assert!(!read_from(&json!({ "dockCover": "yes" })).dock_cover);
    }
}
