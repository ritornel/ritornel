//! Where a file goes on a device: one layout, in names every filesystem a
//! device has will take.

use std::collections::{HashMap, HashSet};

use ritornel_device::mounted::folded;
use ritornel_device::{ObjectPath, names_a_windows_device};
use unicode_normalization::UnicodeNormalization;

use crate::Id;

/// What a target's paths are held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Naming<'a> {
    /// The folder every file is under, itself under the storage root. Empty
    /// for the root itself.
    pub music_root: &'a str,
    /// The bytes before a path on its mount: where a folder target is on
    /// its volume, with the separator after it.
    pub prefix_bytes: usize,
    /// The longest path on the mount, in UTF-8 bytes.
    pub max_bytes: usize,
}

/// What a file is named after.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Names {
    /// The album's artist, or the track's where there is none.
    pub album_artist: Option<String>,
    /// The album.
    pub album: Option<String>,
    /// The title.
    pub title: Option<String>,
    /// The disc, where the album has several.
    pub disc: Option<u32>,
    /// The track's number.
    pub track: Option<u32>,
}

/// One part of a path: composed, with `_` for what FAT forbids, without the
/// dots and spaces FAT drops from an end, and never hidden, since a name
/// that began with a dot would be passed over by a player or taken for one
/// of the system's own files.
pub fn clean(part: &str) -> String {
    let composed: String = part
        .nfc()
        .map(|c| match c {
            '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = composed
        .trim_start()
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let mut cleaned = match trimmed.strip_prefix('.') {
        Some(rest) => format!("_{rest}"),
        None => trimmed.to_owned(),
    };
    if names_a_windows_device(&cleaned) {
        cleaned.insert(0, '_');
    }
    if cleaned.is_empty() {
        cleaned.push('_');
    }
    cleaned
}

/// `part` in at most `bytes`, and never empty. A cut can leave a name that
/// takes a character more, such as a device's, and is then made shorter.
fn shortened(part: &str, bytes: usize) -> String {
    let mut end = bytes.min(part.len());
    loop {
        while !part.is_char_boundary(end) {
            end -= 1;
        }
        let cut = clean(part.get(..end).unwrap_or_default());
        if cut.len() <= bytes || end <= 1 {
            return cut;
        }
        end -= 1;
    }
}

/// Gives each file a path no other has.
#[derive(Debug)]
pub(super) struct Allocator<'a> {
    naming: Naming<'a>,
    /// Every file's path, folded.
    files: HashSet<String>,
    /// Every folder's path, folded, as it is spelled.
    folders: HashMap<String, String>,
}

impl<'a> Allocator<'a> {
    /// `managed` are the paths Ritornel's files have, and `others` those of
    /// files it did not write, beside which a folder is spelled as it is. No
    /// path is kept from one of those: what is there is for the plan to say.
    pub(super) fn new<'p>(
        naming: Naming<'a>,
        managed: impl Iterator<Item = &'p str>,
        others: impl Iterator<Item = &'p str>,
    ) -> Self {
        let mut allocator = Self {
            naming,
            files: HashSet::new(),
            folders: HashMap::new(),
        };
        for path in managed {
            allocator.files.insert(folded(path));
            allocator.note_folders(path);
        }
        for path in others {
            allocator.note_folders(path);
        }
        allocator
    }

    fn note_folders(&mut self, path: &str) {
        for (at, _) in path.match_indices('/') {
            if let Some(folder) = path.get(..at) {
                self.folders
                    .entry(folded(folder))
                    .or_insert_with(|| folder.to_owned());
            }
        }
    }

    /// The folder `name` in `parent`, as it is spelled already where it is.
    fn folder(&self, parent: &str, name: &str) -> String {
        let path = join(parent, name);
        let Some(there) = self.folders.get(&folded(&path)) else {
            return path;
        };
        // The music root is spelled as it is set, which is what a write has
        // to be under.
        let root = self.naming.music_root;
        if root.is_empty() || there.starts_with(&format!("{root}/")) {
            return there.clone();
        }
        let under: Vec<&str> = there.split('/').skip(root.split('/').count()).collect();
        join(root, &under.join("/"))
    }

    /// A path for a file of `names`. `None` when there is no room for one.
    /// Two that differ by nothing, or by case alone, are told apart by a
    /// suffix from the appearance, which is the same every time.
    pub(super) fn allocate(
        &mut self,
        names: &Names,
        extension: &str,
        appearance: Id,
    ) -> Option<String> {
        let digest = blake3::hash(appearance.as_bytes()).to_hex();
        for suffix in [0, 8, 16, 64] {
            let suffix = match digest.get(..suffix) {
                Some("") | None => String::new(),
                Some(hex) => format!(" ({hex})"),
            };
            let path = self.path(names, &suffix, extension)?;
            let key = folded(&path);
            let under_a_file = key
                .match_indices('/')
                .filter_map(|(at, _)| key.get(..at))
                .any(|folder| self.files.contains(folder));
            if !self.files.contains(&key) && !self.folders.contains_key(&key) && !under_a_file {
                self.files.insert(key);
                self.note_folders(&path);
                return Some(path);
            }
        }
        None
    }

    fn path(&self, names: &Names, suffix: &str, extension: &str) -> Option<String> {
        let name = |name: &Option<String>, none: &str| clean(name.as_deref().unwrap_or(none));
        let mut artist = name(&names.album_artist, "Unknown Artist");
        let mut album = name(&names.album, "Unknown Album");
        let mut title = name(&names.title, "Unknown Title");
        let number = number_prefix(names);
        // The title goes first, then the album, then the artist.
        for step in 0..4 {
            let folder = self.folder(self.naming.music_root, &artist);
            let folder = self.folder(&folder, &album);
            // What ends the name is the title only where nothing follows it.
            let path = join(&folder, &format!("{number}{title}{suffix}.{extension}"));
            let over =
                (path.len() + self.naming.prefix_bytes).saturating_sub(self.naming.max_bytes);
            if over == 0 {
                return Some(path);
            }
            let part = match step {
                0 => &mut title,
                1 => &mut album,
                2 => &mut artist,
                _ => return None,
            };
            let keep = part.len().saturating_sub(over).max(1);
            *part = shortened(part, keep);
        }
        None
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn number_prefix(names: &Names) -> String {
    match (names.disc, names.track) {
        (Some(disc), Some(track)) => format!("{disc}-{track:02} "),
        (None, Some(track)) => format!("{track:02} "),
        (_, None) => String::new(),
    }
}

/// A single-component file name for a device that assigns its own persistent
/// object key on write and does not address files by path.
pub(super) fn file_name(names: &Names, extension: &str) -> Option<ObjectPath> {
    let title = clean(names.title.as_deref().unwrap_or("Unknown Title"));
    let number = number_prefix(names);
    let stem = shortened(&title, 180);
    ObjectPath::new(format!("{number}{stem}.{extension}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMING: Naming<'static> = Naming {
        music_root: "Music",
        prefix_bytes: 0,
        max_bytes: 250,
    };

    fn names(artist: &str, album: &str, title: &str) -> Names {
        Names {
            album_artist: Some(artist.to_owned()),
            album: Some(album.to_owned()),
            title: Some(title.to_owned()),
            disc: None,
            track: Some(3),
        }
    }

    fn empty() -> Allocator<'static> {
        Allocator::new(NAMING, std::iter::empty(), std::iter::empty())
    }

    fn id(n: u8) -> Id {
        Id::from_bytes([n; 16])
    }

    #[test]
    fn a_part_is_one_every_filesystem_takes() {
        for (part, cleaned) in [
            ("AC/DC", "AC_DC"),
            ("What? \"Now\": <a|b> *c\\d", "What_ _Now__ _a_b_ _c_d"),
            ("Trailing dots... ", "Trailing dots"),
            ("...And Moss", "_..And Moss"),
            ("._hidden", "__hidden"),
            ("  spaced", "spaced"),
            ("...", "_"),
            ("", "_"),
            ("tab\there", "tab_here"),
            ("e\u{301}te\u{301}", "\u{e9}t\u{e9}"),
            ("Con", "_Con"),
            ("aux.1 kHz", "_aux.1 kHz"),
            ("COM1", "_COM1"),
            ("CONOUT$", "_CONOUT$"),
            ("lpt\u{b9}.b", "_lpt\u{b9}.b"),
            ("Comet", "Comet"),
        ] {
            assert_eq!(clean(part), cleaned, "{part:?}");
            assert_eq!(clean(&clean(part)), clean(part), "{part:?}");
            // Every host reads it as the one name it is.
            let path = ritornel_device::ObjectPath::new(clean(part)).unwrap();
            assert!(
                path.under(std::path::Path::new("volume")).is_some(),
                "{part:?}"
            );
        }
    }

    #[test]
    fn a_path_is_artist_album_disc_track_and_title() {
        let mut paths = empty();
        let mut two_discs = names("Moss Arcade", "Tin Weather", "Paper Kites");
        two_discs.disc = Some(2);
        assert_eq!(
            paths.allocate(&two_discs, "flac", id(1)).unwrap(),
            "Music/Moss Arcade/Tin Weather/2-03 Paper Kites.flac"
        );
        assert_eq!(
            paths.allocate(&Names::default(), "mp3", id(2)).unwrap(),
            "Music/Unknown Artist/Unknown Album/Unknown Title.mp3"
        );
        let mut root = Allocator::new(
            Naming {
                music_root: "",
                ..NAMING
            },
            std::iter::empty(),
            std::iter::empty(),
        );
        assert_eq!(
            root.allocate(&names("A", "B", "C"), "mp3", id(1)).unwrap(),
            "A/B/03 C.mp3"
        );
    }

    #[test]
    fn two_paths_that_differ_only_by_case_get_a_suffix_that_stays_the_same() {
        let suffixed = || {
            let mut paths = empty();
            paths
                .allocate(&names("Moss", "Tin", "Kites"), "mp3", id(1))
                .unwrap();
            paths
                .allocate(&names("Moss", "Tin", "KITES"), "mp3", id(2))
                .unwrap()
        };
        let path = suffixed();
        assert_eq!(path, suffixed());
        assert!(path.starts_with("Music/Moss/Tin/03 KITES ("), "{path}");
        assert!(path.ends_with(").mp3"), "{path}");
        // Nor do two that are one in capitals, as a volume compares them.
        let mut paths = empty();
        paths
            .allocate(&names("Moss", "Tin", "\u{3c3}"), "mp3", id(1))
            .unwrap();
        let path = paths
            .allocate(&names("Moss", "Tin", "\u{3c2}"), "mp3", id(2))
            .unwrap();
        assert!(path.starts_with("Music/Moss/Tin/03 \u{3c2} ("), "{path}");
        // One of another format is another file.
        let mut paths = empty();
        for extension in ["mp3", "flac"] {
            assert_eq!(
                paths
                    .allocate(&names("Moss", "Tin", "Kites"), extension, id(1))
                    .unwrap(),
                format!("Music/Moss/Tin/03 Kites.{extension}")
            );
        }
        // Its own files are never shared, and a folder is spelled as it is.
        let mut paths = Allocator::new(
            NAMING,
            ["Music/MOSS/Tin/03 Kites.mp3"].into_iter(),
            ["Music/Brass/tin/cover.jpg"].into_iter(),
        );
        let path = paths
            .allocate(&names("Moss", "tin", "Kites"), "mp3", id(1))
            .unwrap();
        assert!(path.starts_with("Music/MOSS/Tin/03 Kites ("), "{path}");
        assert_eq!(
            paths
                .allocate(&names("Brass", "TIN", "Kites"), "mp3", id(1))
                .unwrap(),
            "Music/Brass/tin/03 Kites.mp3"
        );
    }

    #[test]
    fn a_folder_is_spelled_as_it_is_there_under_the_root_as_it_is_set() {
        let mut paths = Allocator::new(
            NAMING,
            ["MUSIC/MOSS/Tin/03 Kites.mp3"].into_iter(),
            ["music/Brass/cover.jpg"].into_iter(),
        );
        for (artist, album, path) in [
            ("Moss", "Tin", "Music/MOSS/Tin/03 Lantern.mp3"),
            ("BRASS", "Tin", "Music/Brass/Tin/03 Lantern.mp3"),
        ] {
            assert_eq!(
                paths.allocate(&names(artist, album, "Lantern"), "mp3", id(1)),
                Some(path.to_owned())
            );
        }
        // Nothing goes under a file of Ritornel's own.
        let mut paths = Allocator::new(NAMING, ["Music/Moss"].into_iter(), std::iter::empty());
        assert_eq!(
            paths.allocate(&names("Moss", "Tin", "Kites"), "mp3", id(1)),
            None
        );
    }

    #[test]
    fn a_cut_that_leaves_a_devices_name_is_cut_again() {
        // Every length, so that some leave just "Con".
        for room in 24..60 {
            let mut paths = Allocator::new(
                Naming {
                    max_bytes: room,
                    ..NAMING
                },
                std::iter::empty(),
                std::iter::empty(),
            );
            let mut names = names("Console Moss", "Auxiliary Tin", "Null Kites");
            names.track = None;
            let path = paths.allocate(&names, "mp3", id(1)).unwrap();
            assert!(path.len() <= room, "{path}");
            let path = ritornel_device::ObjectPath::new(path).unwrap();
            assert!(
                path.under(std::path::Path::new("volume")).is_some(),
                "{path}"
            );
        }
        assert_eq!(shortened("Console", 3), "Co");
    }

    #[test]
    fn a_long_path_loses_its_title_then_its_album_then_its_artist() {
        // Two bytes a character, so that a cut has to find a boundary.
        let long = |letters: usize| "\u{e9}".repeat(letters);
        let path = |artist: usize, album: usize, title: usize, prefix_bytes: usize| {
            Allocator::new(
                Naming {
                    prefix_bytes,
                    ..NAMING
                },
                std::iter::empty(),
                std::iter::empty(),
            )
            .allocate(
                &names(&long(artist), &long(album), &long(title)),
                "flac",
                id(1),
            )
        };
        let parts = |path: &str| -> Vec<usize> {
            path.split('/').map(|part| part.chars().count()).collect()
        };
        for prefix in [0, 40] {
            for (artist, album, title) in
                [(20, 20, 200), (30, 200, 30), (200, 30, 30), (200, 200, 200)]
            {
                let made = path(artist, album, title, prefix).unwrap();
                assert!(made.len() + prefix <= 250, "{}", made.len());
                assert!(made.len() + prefix > 250 - 4, "no shorter than it must be");
                let [_, its_artist, its_album, name] = parts(&made)[..] else {
                    panic!("{made}");
                };
                match (artist, album) {
                    (20, _) => assert_eq!((its_artist, its_album), (20, 20)),
                    (30, _) => assert_eq!(its_artist, 30),
                    _ => assert!(its_artist < 200),
                }
                // The number and the format are never what goes.
                assert!(name >= "03 \u{e9}.flac".chars().count(), "{made}");
                assert!(made.ends_with(".flac"));
            }
        }
        assert_eq!(path(5, 5, 5, 245), None);
        // A cut leaves no space or dot at an end.
        let mut title = "a".repeat(220);
        title.push_str(" . b");
        let made = empty()
            .allocate(&names("A", "B", &title), "mp3", id(1))
            .unwrap();
        assert!(made.len() <= 250);
    }
}
