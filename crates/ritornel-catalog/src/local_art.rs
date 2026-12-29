//! Folder covers, in order of preference. The walk supplies candidate files
//! and their metadata. Only names selected here need to be opened.

use std::collections::BTreeMap;
use std::path::Path;

use ritornel_domain::normalize::normalize;
use ritornel_domain::payload::FolderImage;
use ritornel_domain::{disc_marker, disc_of_folder};

use crate::walk::{Seen, file_name, folder_of};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Match {
    Standard,
    Front,
    Album,
}

fn standard(stem: &str) -> bool {
    ["cover", "folder", "front"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
}

pub(crate) fn standard_sibling(name: &str) -> bool {
    !name.contains('/')
        && name
            .rsplit_once('.')
            .is_some_and(|(stem, _)| standard(stem))
}

/// Only the original three sibling names allow a link to the final file.
/// The scan and subsequent requests for the bytes use the same rule.
pub(crate) fn read(root: &Path, rel: &str, name: &str, cap: u64) -> std::io::Result<Vec<u8>> {
    if !standard_sibling(name) {
        return crate::artist_pictures::read_inside(root, rel, cap);
    }
    let bytes = crate::walk::read_under(root, rel, cap)?;
    if bytes.len() as u64 > cap {
        return Err(ritornel_audio::platform::refused("larger than it may be"));
    }
    Ok(bytes)
}

/// The folder of the album an audio file is on: its own, or the one above
/// where its own holds one disc.
pub(crate) fn album_folder(audio: &str) -> &str {
    let folder = folder_of(audio);
    let name = file_name(folder);
    let is_disc = disc_folder(name) || disc_of_folder(name).is_some();
    if is_disc { folder_of(folder) } else { folder }
}

fn disc_folder(name: &str) -> bool {
    let marker = name.split_once(" - ").map_or(name, |(disc, _)| disc);
    if disc_marker(marker).is_some() {
        return true;
    }
    let Some((prefix, number)) = marker.split_once(' ') else {
        return false;
    };
    matches!(prefix.to_ascii_lowercase().as_str(), "cd" | "disc" | "disk")
        && matches!(
            number.to_ascii_lowercase().as_str(),
            "one" | "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "ten"
        )
}

fn classify(stem: &str, album: &str) -> Option<Match> {
    if standard(stem) {
        return Some(Match::Standard);
    }
    let mut words = String::new();
    let mut lower = false;
    for c in stem.chars() {
        if lower && c.is_ascii_uppercase() {
            words.push(' ');
        }
        words.push(c.to_ascii_lowercase());
        lower = c.is_ascii_lowercase();
    }
    let mut front = false;
    let mut after_album = false;
    for word in words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let word = word.trim_matches(|c: char| c.is_ascii_digit());
        match word {
            "thumb" | "thumbs" | "thumbnail" | "thumbnails" | "back" | "backside" | "rear"
            | "disc" | "discs" | "disk" | "disks" | "cd" | "tray" | "trays" | "inside"
            | "inlay" | "inlays" | "booklet" | "booklets" | "spine" | "spines" | "obi"
            | "insert" | "inserts" | "matrix" | "label" | "sticker" | "stickers" | "inner" => {
                return None;
            }
            "front" | "cover" | "albumart" => front = true,
            "art" if after_album => front = true,
            _ => {}
        }
        after_album = word == "album";
    }
    if front {
        return Some(Match::Front);
    }
    let key = normalize(stem);
    let matches = !key.is_empty()
        && (key == normalize(album)
            || album
                .split_once(" - ")
                .is_some_and(|(_, title)| key == normalize(title)));
    matches.then_some(Match::Album)
}

pub(crate) fn extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp"
        )
    })
}

/// A path from the audio folder, plus the root-relative file the walk found.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub name: String,
    pub file: Seen,
    order: (bool, Match, bool),
    link: bool,
}

pub(crate) type Images = BTreeMap<String, Vec<Candidate>>;

/// Index direct images and one level of Artwork, then let disc folders
/// inherit from that index only. Nested discs never inherit twice.
pub(crate) fn index(root: &Path, files: &[Seen], images: Vec<(Seen, bool)>) -> Images {
    let mut local = Images::new();
    for (file, link) in images {
        let folder = folder_of(&file.path);
        let name = file_name(&file.path);
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        let later = matches!(ext.to_ascii_lowercase().as_str(), "gif" | "webp" | "bmp");
        let mut add = |album: &str, artwork: bool| {
            let title = if album.is_empty() {
                root.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
            } else {
                file_name(album)
            };
            if let Some(kind) = classify(stem, title) {
                local.entry(album.to_owned()).or_default().push(Candidate {
                    name: if artwork {
                        format!("{}/{name}", file_name(folder))
                    } else {
                        name.to_owned()
                    },
                    file: file.clone(),
                    order: (artwork, kind, later),
                    link,
                });
            }
        };
        add(folder, false);
        if !link && file_name(folder).eq_ignore_ascii_case("artwork") {
            add(folder_of(folder), true);
        }
    }
    for images in local.values_mut() {
        images.sort_by(|a, b| (a.order, &a.name).cmp(&(b.order, &b.name)));
    }
    let mut discs = Images::new();
    for folder in files.iter().map(|file| folder_of(&file.path)) {
        if !discs.contains_key(folder)
            && disc_folder(file_name(folder))
            && let Some(parent) = local.get(folder_of(folder))
        {
            let mut own = local.get(folder).cloned().unwrap_or_default();
            own.extend(
                parent
                    .iter()
                    .filter(|c| !c.link)
                    .cloned()
                    .map(|mut candidate| {
                        candidate.name.insert_str(0, "../");
                        candidate
                    }),
            );
            discs.insert(folder.to_owned(), own);
        }
    }
    local.extend(discs);
    local
}

/// Keep even rejected candidates' file stamps in the payload so unchanged
/// audio folders need no reads. Only eligible files get revision_image rows.
pub(crate) fn eligible(image: &FolderImage) -> bool {
    if standard_sibling(&image.name) {
        return true;
    }
    let (Some(w), Some(h)) = (image.picture.width, image.picture.height) else {
        return false;
    };
    w.min(h) >= 300 && u64::from(w.min(h)) * 100 >= u64::from(w.max(h)) * 85
}

/// Resolve only the layouts the scanner records. No parent component reaches
/// the filesystem, even for an audio file directly under the root.
pub(crate) fn path(audio: &str, name: &str) -> Option<String> {
    ritornel_audio::platform::plain_path(audio).ok()?;
    let folder = folder_of(audio);
    let (base, name) = match name.strip_prefix("../") {
        Some(rest) => {
            if !disc_folder(file_name(folder)) {
                return None;
            }
            (folder_of(folder), rest)
        }
        None => (folder, name),
    };
    let (_, dirs) = ritornel_audio::platform::plain_path(name).ok()?;
    if !dirs.is_empty() && !matches!(dirs.as_slice(), [dir] if dir.eq_ignore_ascii_case("artwork"))
    {
        return None;
    }
    Some(if base.is_empty() {
        name.to_owned()
    } else {
        format!("{base}/{name}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_by_word_or_normalized_album() {
        for name in [
            "cover.jpg",
            "Folder.JPG",
            "front.png",
            "COVER.jpeg",
            "cover.gif",
            "Folder.WebP",
            "front.BMP",
        ] {
            assert!(extension(name));
            let stem = name.split_once('.').unwrap().0;
            assert_eq!(classify(stem, ""), Some(Match::Standard));
        }
        for name in ["cover.txt", "cover", "cover.tiff", "cover.jpg.bak"] {
            assert!(!extension(name));
        }
        for name in [
            "01_front",
            "FrontCover",
            "a.cover",
            "album art",
            "albumart",
            "cover-art",
            "discovery front",
        ] {
            assert_eq!(classify(name, ""), Some(Match::Front), "{name}");
        }
        for name in ["blue_arc", "quartet blue arc"] {
            assert_eq!(classify(name, "Quartet - Blue Arc"), Some(Match::Album));
        }
        for name in [
            "discover",
            "frontier",
            "photo",
            "scan001",
            "random",
            "album artist",
        ] {
            assert_eq!(classify(name, "Orbit"), None, "{name}");
        }
    }

    #[test]
    fn negative_words_override_both_front_and_album_matches() {
        for word in [
            "BackCover",
            "02back",
            "2cd",
            "backside",
            "thumbs",
            "thumbnails",
            "discs",
            "disks",
            "booklets",
            "inlays",
            "trays",
            "spines",
            "inserts",
            "stickers",
            "thumb",
            "thumbnail",
            "back",
            "rear",
            "disc",
            "disk",
            "cd",
            "tray",
            "inside",
            "inlay",
            "booklet",
            "spine",
            "obi",
            "insert",
            "matrix",
            "label",
            "sticker",
            "inner",
            "disc1",
            "booklet_01",
            "tray_inlay",
        ] {
            assert_eq!(classify(word, word), None, "{word}");
            assert_eq!(classify(&format!("{word}_cover"), ""), None, "{word}");
            assert_eq!(classify(&format!("front-{word}"), ""), None, "{word}");
        }
    }

    #[test]
    fn album_folder_is_above_its_discs() {
        for disc in [
            "CD1",
            "Disc 1 [FLAC]",
            "Night Drives (Disc 2)",
            "CD1 - Live",
        ] {
            assert_eq!(album_folder(&format!("A/{disc}/1.flac")), "A", "{disc}");
        }
        assert_eq!(album_folder("A/Night Drives/1.flac"), "A/Night Drives");
    }

    #[test]
    fn only_one_disc_level_and_one_artwork_level_resolve() {
        for disc in ["CD1", "cd 2", "Disc 1", "Disk 2", "CD1 - Live", "Disc One"] {
            let audio = format!("A/{disc}/song.flac");
            assert_eq!(path(&audio, "../cover.jpg").as_deref(), Some("A/cover.jpg"));
            assert_eq!(
                path(&audio, "../ARTWORK/cover.jpg").as_deref(),
                Some("A/ARTWORK/cover.jpg")
            );
        }
        assert_eq!(
            path("CD1/x.flac", "../cover.jpg").as_deref(),
            Some("cover.jpg")
        );
        assert_eq!(path("x.flac", "../cover.jpg"), None);
        assert_eq!(path("Album/x.flac", "../cover.jpg"), None);
        for name in [
            "../../cover.jpg",
            "/cover.jpg",
            "Artwork/../cover.jpg",
            ".././cover.jpg",
            "../Artwork/Artwork/cover.jpg",
            "../scans/cover.jpg",
            "Artwork//cover.jpg",
        ] {
            assert_eq!(path("Album/CD1/x.flac", name), None, "{name}");
        }
    }
}
