//! Writing a rip out: a folder of FLAC files with their tags and cover, the
//! rip's log and its CUE sheet.
//!
//! The folder is made under another name beside its place and moved there once
//! whole, so that a scan never finds half an album, and nothing that is
//! already there is ever written over.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flac_codec::byteorder::LittleEndian;
use flac_codec::encode::{FlacByteWriter, Options};
use flac_codec::metadata::{Picture, PictureType};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as Symphonia;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::album::{Album, Credit};
use crate::drive::Model;
use crate::extract::{Rip, Track, bytes};
use crate::lookup::Cover;
use crate::toc::{Entry, SECTOR_SAMPLES, msf};

/// Everything a rip's folder is made from.
#[derive(Debug)]
pub struct About<'a> {
    pub album: Option<&'a Album>,
    pub cover: Option<&'a Cover>,
    pub drive: &'a Model,
    /// The date and time of the rip, as the log prints it.
    pub when: &'a str,
}

/// The most sectors held in memory at once while files are encoded: ten
/// minutes, or 100 MB, unless one track is longer.
const AT_ONCE: u32 = 45_000;
/// Writing an album takes seconds, so a folder in the making this old was left
/// by a program that stopped.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);

/// A folder that is taken away again unless it is kept. It is made as any other
/// is, with the rights new folders have, since it becomes the album's.
struct Stage(Option<PathBuf>);

/// What the name of one starts with. It says whose it is, since one that was
/// left behind is deleted.
const STAGE: &str = ".ritornel-rip-";

impl Stage {
    /// Makes one in the folder for rips.
    fn new(library: &Path) -> io::Result<Self> {
        fs::create_dir_all(library)?;
        for number in 0..1000 {
            let path = library.join(format!("{STAGE}{number}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(Some(path))),
                // Another rip's.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("no name is free for a rip in the making"))
    }

    /// Deletes those older than `age`.
    fn clear(library: &Path, age: Duration) -> io::Result<()> {
        for entry in fs::read_dir(library)?.flatten() {
            let made = entry.metadata().and_then(|about| about.modified());
            let old = made.is_ok_and(|made| made.elapsed().is_ok_and(|since| since > age));
            if old && entry.file_name().to_string_lossy().starts_with(STAGE) {
                // One that stays is no reason not to write an album.
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        Ok(())
    }

    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    /// Moves it to its place, where it stays.
    fn keep(&mut self, place: &Path) -> io::Result<()> {
        fs::rename(self.path(), place)?;
        self.0 = None;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// The date and time now, as the log prints it.
pub fn now() -> String {
    jiff::ZonedDateTime::now()
        .strftime("%Y-%m-%d %H:%M %:z")
        .to_string()
}

/// Writes the rip under `library` and gives the folder.
pub fn write(rip: &mut Rip, about: &About<'_>, library: &Path) -> io::Result<PathBuf> {
    let place = library.join(folder(rip, about.album));
    let mut stage = Stage::new(library)?;
    Stage::clear(library, ABANDONED)?;

    let mut picture = None;
    if let Some(cover) = about.cover {
        let extension = if cover.mime == "image/png" {
            "png"
        } else {
            "jpg"
        };
        fs::write(
            stage.path().join(format!("cover.{extension}")),
            &cover.bytes,
        )?;
        picture = Picture::new(PictureType::FrontCover, "", cover.bytes.as_slice()).ok();
    }

    let names: Vec<String> = (0..rip.tracks.len())
        .map(|track| file_name(rip, about.album, track))
        .collect();
    let mut wanted = Vec::new();
    if let Some(hidden) = rip.hidden.clone() {
        let title = "Hidden track".to_owned();
        let mut tags = tags(rip, about.album, None);
        tags.push(("TITLE", title));
        tags.push(("TRACKNUMBER", "0".to_owned()));
        wanted.push((hidden_name(), hidden.start, hidden.end, tags));
    }
    for (at, (track, name)) in rip.tracks.iter().zip(&names).enumerate() {
        let tags = tags(rip, about.album, Some(at));
        wanted.push((name.clone(), track.entry.start, track.end, tags));
    }
    // Reading the spool is quick and encoding is not, so each file is encoded
    // on a thread of its own, as many at a time as there is room for.
    let threads = std::thread::available_parallelism().map_or(2, usize::from);
    let mut left = wanted.as_slice();
    while !left.is_empty() {
        let mut sectors = 0;
        let fits = left.iter().take(threads.clamp(1, 8)).take_while(|file| {
            sectors += file.2 - file.1;
            sectors <= AT_ONCE
        });
        let (files, rest) = left.split_at(fits.count().max(1));
        left = rest;
        let mut ready = Vec::new();
        for (name, start, end, tags) in files {
            let from = i64::from(*start) * SECTOR_SAMPLES as i64;
            let count = (end - start) as usize * SECTOR_SAMPLES;
            ready.push((name, bytes(&rip.spool.samples(from, count)?), tags));
        }
        std::thread::scope(|scope| {
            let running: Vec<_> = ready
                .iter()
                .map(|(name, audio, tags)| {
                    let path = stage.path().join(name);
                    let picture = picture.as_ref();
                    scope.spawn(move || encode(audio, tags, picture, &path))
                })
                .collect();
            running.into_iter().try_for_each(|encoding| {
                encoding
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("an encoder's thread stopped")))
            })
        })?;
    }

    let title = about.album.map_or("Unknown album", |a| a.title.as_str());
    let base = plain(title);
    fs::write(
        stage.path().join(format!("{base}.log")),
        log(rip, about, &names),
    )?;
    fs::write(
        stage.path().join(format!("{base}.cue")),
        cue(rip, about.album, &names),
    )?;

    // Not before, or a scan would find an artist's folder with nothing in it.
    fs::create_dir_all(place.parent().unwrap_or(library))?;
    for copy in 1.. {
        let mut place = place.clone();
        if copy > 1 {
            let name = place.file_name().unwrap_or_default().to_string_lossy();
            place.set_file_name(format!("{name} ({copy})"));
        }
        if place.exists() {
            continue;
        }
        stage.keep(&place)?;
        return Ok(place);
    }
    Err(io::Error::other("no name is free for the album's folder"))
}

/// Encodes one file, then reads back what reached the disk and compares it.
fn encode(
    audio: &[u8],
    tags: &[(&str, String)],
    picture: Option<&Picture>,
    path: &Path,
) -> io::Result<()> {
    let mut options = Options::best();
    for (field, value) in tags {
        options = options.tag(field, value);
    }
    if let Some(picture) = picture {
        options = options.picture(picture.clone());
    }
    let length = Some(audio.len() as u64);
    let mut flac = FlacByteWriter::<_, LittleEndian>::create_cdda(path, options, length)
        .map_err(io::Error::other)?;
    flac.write_all(audio)?;
    flac.finalize().map_err(io::Error::other)?;

    if checksum(path).map_err(io::Error::other)? != crc32fast::hash(audio) {
        return Err(io::Error::other(format!(
            "{} does not read back as it was ripped",
            path.display()
        )));
    }
    Ok(())
}

/// The CRC-32 of a file's audio, by the decoder that will play it. It is not
/// the encoder's own, which could be wrong the same way twice.
fn checksum(path: &Path) -> Result<u32, Symphonia> {
    let stream = MediaSourceStream::new(
        Box::new(File::open(path)?),
        MediaSourceStreamOptions::default(),
    );
    let mut format = symphonia::default::get_probe().probe(
        &Hint::new(),
        stream,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let params = format
        .default_track(TrackType::Audio)
        .and_then(|track| track.codec_params.as_ref()?.audio())
        .ok_or(Symphonia::Unsupported("a file with no audio in it"))?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())?;
    let (mut samples, mut bytes) = (Vec::<i16>::new(), Vec::new());
    let mut sum = crc32fast::Hasher::new();
    while let Some(packet) = format.next_packet()? {
        decoder
            .decode(&packet)?
            .copy_to_vec_interleaved(&mut samples);
        bytes.clear();
        bytes.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        sum.update(&bytes);
    }
    Ok(sum.finalize())
}

fn hidden_name() -> String {
    "00 Hidden track.flac".to_owned()
}

fn file_name(rip: &Rip, album: Option<&Album>, track: usize) -> String {
    let number = rip.tracks.get(track).map_or(0, |t| t.entry.number);
    let title = album
        .and_then(|a| a.songs.get(track))
        .map_or_else(|| format!("Track {number:02}"), |song| song.title.clone());
    format!("{number:02} {}.flac", plain(&title))
}

/// `Artist/Album (Year)`, with a folder for each disc of a set.
fn folder(rip: &Rip, album: Option<&Album>) -> PathBuf {
    let Some(album) = album else {
        let id = rip.toc.musicbrainz().unwrap_or_default();
        return Path::new("Unknown artist").join(format!("Unknown album {}", plain(&id)));
    };
    let year = album
        .first_date
        .as_deref()
        .or(album.date.as_deref())
        .and_then(|date| date.get(..4));
    let name = match year {
        Some(year) => format!("{} ({year})", album.title),
        None => album.title.clone(),
    };
    let folder = Path::new(&plain(&album.artist.text)).join(plain(&name));
    if album.discs > 1 {
        folder.join(format!("Disc {}", album.disc))
    } else {
        folder
    }
}

/// A name every system can hold: no separators or reserved characters, not
/// too long, and nothing Windows or a hidden file would trip on at its ends.
fn plain(name: &str) -> String {
    let mut plain: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '|' => '-',
            '"' => '\'',
            '*' | '?' | '<' | '>' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    while plain.len() > 180 {
        plain.pop();
    }
    let plain = plain.trim().trim_end_matches('.').trim_end();
    // Names Windows keeps for devices, whatever follows a dot.
    let stem = plain.split('.').next().unwrap_or_default().trim_end();
    let numbered = stem.len() == 4 && stem.ends_with(|c: char| c.is_ascii_digit());
    let device = match stem.to_ascii_uppercase().as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        stem => numbered && (stem.starts_with("COM") || stem.starts_with("LPT")),
    };
    match plain.strip_prefix('.') {
        Some(rest) => format!("_{rest}"),
        None if device => format!("_{plain}"),
        None if plain.is_empty() => "_".to_owned(),
        None => plain.to_owned(),
    }
}

fn tags(rip: &Rip, album: Option<&Album>, track: Option<usize>) -> Vec<(&'static str, String)> {
    let mut tags: Vec<(&'static str, String)> = Vec::new();
    let mut add = |field: &'static str, value: Option<String>| {
        tags.extend(value.filter(|v| !v.is_empty()).map(|v| (field, v)));
    };
    if let Some(album) = album {
        add("ALBUM", Some(album.title.clone()));
        add("ALBUMARTIST", Some(album.artist.text.clone()));
        add("ALBUMARTISTSORT", Some(album.artist.sort.clone()));
        add("DATE", album.date.clone());
        add("ORIGINALDATE", album.first_date.clone());
        add("DISCNUMBER", Some(album.disc.to_string()));
        add("DISCTOTAL", Some(album.discs.to_string()));
        for kind in &album.kinds {
            add("RELEASETYPE", Some(kind.to_lowercase()));
        }
        add(
            "RELEASESTATUS",
            album.status.clone().map(|s| s.to_lowercase()),
        );
        add("RELEASECOUNTRY", album.country.clone());
        add("MUSICBRAINZ_ALBUMID", Some(album.release_id.clone()));
        add("MUSICBRAINZ_RELEASEGROUPID", album.group_id.clone());
        for id in &album.artist.ids {
            add("MUSICBRAINZ_ALBUMARTISTID", Some(id.clone()));
        }
    }
    add("MEDIA", Some("CD".to_owned()));
    add("MUSICBRAINZ_DISCID", rip.toc.musicbrainz());
    // The disc's own word before the catalogue's.
    let barcode = rip.barcode.clone();
    add("BARCODE", barcode.or_else(|| album?.barcode.clone()));
    add("TRACKTOTAL", Some(rip.tracks.len().to_string()));
    let song = track.and_then(|track| album?.songs.get(track));
    let artist =
        |field, ids, credit: &Credit, add: &mut dyn FnMut(&'static str, Option<String>)| {
            add(field, Some(credit.text.clone()));
            for id in &credit.ids {
                add(ids, Some(id.clone()));
            }
        };
    if let Some(song) = song {
        add("TITLE", Some(song.title.clone()));
        artist("ARTIST", "MUSICBRAINZ_ARTISTID", &song.artist, &mut add);
        add("ARTISTSORT", Some(song.artist.sort.clone()));
        add("MUSICBRAINZ_TRACKID", Some(song.recording_id.clone()));
        add("MUSICBRAINZ_RELEASETRACKID", Some(song.track_id.clone()));
    } else if let Some(album) = album {
        artist("ARTIST", "MUSICBRAINZ_ARTISTID", &album.artist, &mut add);
    }
    if let Some(track) = track.and_then(|track| rip.tracks.get(track)) {
        add("TRACKNUMBER", Some(track.entry.number.to_string()));
        add("ISRC", track.isrc.clone());
        if track.pre_emphasis {
            add("PRE_EMPHASIS", Some("1".to_owned()));
        }
    }
    tags
}

/// The rip's own account of itself. Its table of sectors is laid out as other
/// rippers print theirs, so what reads their logs reads this one.
pub fn log(rip: &Rip, about: &About<'_>, names: &[String]) -> String {
    let mut text = String::new();
    let out = &mut text;
    let mut line = |label: &str, value: String| {
        let _ = writeln!(out, "{}", format!("{label:<18}{value}").trim_end());
    };
    line(
        "Ritornel",
        format!("{} CD rip log", env!("CARGO_PKG_VERSION")),
    );
    line("Ripped", about.when.to_owned());
    if let Some(album) = about.album {
        line("Album", format!("{} / {}", album.artist.text, album.title));
        line("Release", album.release_id.clone());
    }
    line("", String::new());
    line(
        "Drive",
        format!("{} ({})", about.drive, about.drive.revision.trim()),
    );
    line("Read offset", samples(rip.options.offset));
    let used = |on| {
        if on {
            "used"
        } else {
            "not offered by the drive"
        }
    };
    line("Error pointers", used(rip.extras.c2).to_owned());
    line("Subchannel", used(rip.extras.subcode).to_owned());
    if rip.beyond_reach > 0 {
        line(
            "Out of reach",
            format!(
                "{} at the disc's edge, left silent",
                count(rip.beyond_reach, "sample")
            ),
        );
    }
    if rip.times_away > 0 {
        line(
            "Drive lost",
            format!("{}, and resumed", count(rip.times_away, "time")),
        );
    }
    line("", String::new());
    line("Disc ID", rip.toc.musicbrainz().unwrap_or_default());
    let id = rip.toc.accurate_rip();
    line(
        "AccurateRip ID",
        format!(
            "{:03}-{:08x}-{:08x}-{:08x}",
            id.tracks, id.id1, id.id2, id.cddb
        ),
    );
    line("Disc CRC-32", format!("{:08X}", rip.disc_crc));
    if let Some(barcode) = &rip.barcode {
        line("Barcode", barcode.clone());
    }
    if let Some(entry) = &rip.repaired_from {
        line("Repaired from", format!("CTDB entry {entry}"));
    }
    line("", String::new());
    line("Result", verdict(rip));

    text.push_str("\nTOC\n\n");
    text.push_str("     Track |   Start  |  Length  | Start sector | End sector\n");
    text.push_str("    ---------------------------------------------------------\n");
    let audio = rip.toc.audio();
    let next = |entry: &Entry| rip.toc.entries.iter().find(|e| e.start > entry.start);
    for entry in &rip.toc.entries {
        let own = audio.iter().find(|(e, _)| e.number == entry.number);
        // A data track ends the disc, or runs to the next.
        let end = match own {
            Some((_, end)) => *end,
            None => next(entry).map_or(rip.toc.lead_out, |next| next.start),
        };
        let _ = writeln!(
            text,
            "       {:>2}  | {} | {} |    {:>6}    |   {:>6}{}",
            entry.number,
            msf(entry.start),
            msf(end - entry.start),
            entry.start,
            end - 1,
            if entry.data { "   (data)" } else { "" }
        );
    }

    for (track, name) in rip.tracks.iter().zip(names) {
        let _ = writeln!(text, "\nTrack {:02}", track.entry.number);
        for (label, value) in track_lines(track, name) {
            let _ = writeln!(text, "    {label:<14}{value}");
        }
    }
    text
}

fn count(number: u32, of: &str) -> String {
    format!("{number} {of}{}", if number == 1 { "" } else { "s" })
}

fn samples(off: i32) -> String {
    let sign = if off < 0 { '-' } else { '+' };
    format!("{sign}{}", count(off.unsigned_abs(), "sample"))
}

fn verdict(rip: &Rip) -> String {
    let tracks = |of: fn(&Track) -> bool| rip.tracks.iter().filter(|t| of(t)).count() as u32;
    let all = rip.tracks.len();
    let proven = tracks(|t| t.proof.found());
    let doubtful = tracks(|t| !t.sure());
    if doubtful > 0 {
        format!("{} of {all} not certain", count(doubtful, "track"))
    } else if proven as usize == all {
        "every track matched by other people's rips".to_owned()
    } else if proven == 0 {
        "no track matched by other people's rips, but each settled by reading it again".to_owned()
    } else {
        format!(
            "{} of {all} matched by other people's rips, and the rest settled by reading them again",
            count(proven, "track")
        )
    }
}

fn track_lines(track: &Track, name: &str) -> Vec<(&'static str, String)> {
    let mut lines = vec![("File", name.to_owned())];
    if let Some(gap) = track.gap {
        lines.push(("Gap before", msf(track.entry.start - gap)));
    }
    if let Some(isrc) = &track.isrc {
        lines.push(("ISRC", isrc.clone()));
    }
    if track.pre_emphasis {
        lines.push(("Pre-emphasis", "yes, left in".to_owned()));
    }
    lines.push(("Peak", format!("{:.2} %", track.peak * 100.0)));
    lines.push(("CRC-32", format!("{:08X}", track.crc)));
    lines.push((
        "AccurateRip",
        format!(
            "{:08X} (v1) {:08X} (v2), {}",
            track.sums.v1,
            track.sums.v2,
            match track.proof.accurate_rip {
                Some(found) if found.shift == 0 => {
                    format!("the same as {}", count(found.confidence, "rip"))
                }
                Some(found) => format!(
                    "the same as {} of a pressing {} off",
                    count(found.confidence, "rip"),
                    samples(found.shift)
                ),
                None => "not found".to_owned(),
            }
        ),
    ));
    lines.push((
        "CTDB",
        match track.proof.ctdb {
            0 => "not found".to_owned(),
            rips => format!("the same as {}", count(rips, "rip")),
        },
    ));
    let mut read = match track.reread {
        0 if track.proof.found() => "once, with nothing in doubt".to_owned(),
        0 => "twice, the same both times".to_owned(),
        sectors => format!("{} again and again", count(sectors, "sector")),
    };
    if track.voted > 0 {
        let _ = write!(read, ", {} settled sample by sample", track.voted);
    }
    lines.push(("Read", read));
    if track.repaired > 0 {
        let repaired = count(track.repaired, "sample");
        lines.push(("Repaired", format!("{repaired} from CTDB")));
    }
    if track.doubtful > 0 {
        lines.push(("In doubt", count(track.doubtful, "sector")));
    } else if track.odd_one_out {
        lines.push((
            "In doubt",
            "it differs from every other rip of it, though most of the disc does not".to_owned(),
        ));
    }
    lines
}

/// A CUE sheet of the files. A track's gap is at the end of the file before
/// it, where the disc has it.
pub fn cue(rip: &Rip, album: Option<&Album>, names: &[String]) -> String {
    // A sheet has no way to write a double quote.
    let quote = |text: &str| format!("\"{}\"", text.replace('"', "'"));
    let mut text = String::new();
    let out = &mut text;
    if let Some(barcode) = &rip.barcode {
        let _ = writeln!(out, "CATALOG {barcode}");
    }
    let _ = writeln!(out, "REM DISCID {:08X}", rip.toc.cddb());
    if let Some(album) = album {
        if let Some(date) = &album.date {
            let _ = writeln!(out, "REM DATE {date}");
        }
        let _ = writeln!(out, "PERFORMER {}", quote(&album.artist.text));
        let _ = writeln!(out, "TITLE {}", quote(&album.title));
    }
    let head = |out: &mut String, at: usize, track: &Track| {
        let _ = writeln!(out, "  TRACK {:02} AUDIO", track.entry.number);
        if let Some(song) = album.and_then(|a| a.songs.get(at)) {
            let _ = writeln!(out, "    TITLE {}", quote(&song.title));
            let _ = writeln!(out, "    PERFORMER {}", quote(&song.artist.text));
        }
        if let Some(isrc) = &track.isrc {
            let _ = writeln!(out, "    ISRC {isrc}");
        }
        if track.pre_emphasis {
            let _ = writeln!(out, "    FLAGS PRE");
        }
    };
    if rip.hidden.is_some() {
        let _ = writeln!(out, "FILE {} WAVE", quote(&hidden_name()));
        if let Some(first) = rip.tracks.first() {
            head(out, 0, first);
            let _ = writeln!(out, "    INDEX 00 00:00:00");
        }
    }
    for (at, (track, name)) in rip.tracks.iter().zip(names).enumerate() {
        let _ = writeln!(out, "FILE {} WAVE", quote(name));
        // One whose gap was in the file before has its heading there.
        let begun = if at == 0 {
            rip.hidden.is_some()
        } else {
            track.gap.is_some()
        };
        if !begun {
            head(out, at, track);
            if at == 0 && track.entry.start > 0 {
                let _ = writeln!(out, "    PREGAP {}", msf(track.entry.start));
            }
        }
        let _ = writeln!(out, "    INDEX 01 00:00:00");
        for (index, sector) in &track.indexes {
            if let Some(within) = sector.checked_sub(track.entry.start) {
                let _ = writeln!(out, "    INDEX {index:02} {}", msf(within));
            }
        }
        if let Some(next) = rip.tracks.get(at + 1)
            && let Some(gap) = next.gap.and_then(|gap| gap.checked_sub(track.entry.start))
        {
            head(out, at + 1, next);
            let _ = writeln!(out, "    INDEX 00 {}", msf(gap));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ritornel_domain::layout::{self, AudioFile, Folder, Method, Sidecar};
    use ritornel_domain::{SidecarRevisionKey, SourceItemKey};

    use super::*;
    use crate::album::Song;
    use crate::drive::{Drive, Extras};
    use crate::extract::{Event, Known, Options, Watch, rip};
    use crate::sim::SimDrive;
    use crate::toc::{DiscToc, Entry};

    struct Quiet;
    impl Watch for Quiet {
        fn on(&mut self, _event: Event<'_>) -> bool {
            true
        }
    }

    fn ripped(starts: [u32; 3]) -> (Rip, Model) {
        let entry = |(number, start)| Entry {
            number,
            start,
            data: false,
            pre_emphasis: number == 2,
        };
        let toc = DiscToc::checked((1..).zip(starts).map(entry).collect(), 1200).unwrap();
        let audio = (0..1200 * SECTOR_SAMPLES as u32)
            .map(|n| n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF)
            .collect();
        let extras = Extras {
            c2: true,
            subcode: true,
        };
        let mut drive = SimDrive::new(toc.clone(), audio, 0, extras);
        let known = Known::default();
        let rip = rip(
            &mut drive,
            &toc,
            Options::default(),
            &known,
            &mut |_| None,
            &mut Quiet,
        );
        (rip.unwrap(), drive.model().clone())
    }

    fn album() -> Album {
        let artist = Credit {
            text: "Orla Finch".to_owned(),
            sort: "Finch, Orla".to_owned(),
            ids: vec!["a1".to_owned()],
            ..Default::default()
        };
        let song = |title: &str| Song {
            title: title.to_owned(),
            artist: artist.clone(),
            recording_id: "r".to_owned(),
            track_id: "t".to_owned(),
            ..Default::default()
        };
        Album {
            release_id: "r1".to_owned(),
            group_id: None,
            title: "Is It: \"Tides\"?".to_owned(),
            artist: artist.clone(),
            date: Some("2001-02-03".to_owned()),
            first_date: Some("1999".to_owned()),
            country: None,
            barcode: None,
            status: None,
            kinds: Vec::new(),
            note: None,
            disc: 2,
            discs: 2,
            has_cover: false,
            songs: vec![song("Low/High"), song("...And Out"), song("Ebb")],
            ..Default::default()
        }
    }

    fn names(rip: &Rip, album: &Album) -> Vec<String> {
        (0..3).map(|n| file_name(rip, Some(album), n)).collect()
    }

    /// What the library's own scan makes of a folder with this sidecar.
    fn scanned(rip: &Rip, names: &[String], sidecar: &str, text: String) -> (String, Method) {
        let files = (1..)
            .zip(rip.tracks.iter().zip(names))
            .map(|(track, (ripped, name))| AudioFile {
                item: SourceItemKey::from_raw(track),
                name: name.clone(),
                track: Some(track as u64),
                title: None,
                sectors: Some(u64::from(ripped.end - ripped.entry.start)),
                present: true,
            })
            .collect();
        let folder = Folder {
            path: "a".to_owned(),
            files,
        };
        let sidecar = Sidecar {
            revision: SidecarRevisionKey::from_raw(1),
            name: sidecar.to_owned(),
            bytes: text.into_bytes(),
        };
        let sidecars = BTreeMap::from([("a".to_owned(), vec![sidecar])]);
        let found = layout::layouts(&[folder], &sidecars);
        let layout = &found[0].layouts[0];
        assert_eq!(layout.tracks.len(), 3);
        assert!(!layout.provisional);
        (layout.disc_id.clone(), layout.found[0].0)
    }

    #[test]
    fn library_reads_the_disc_id_from_the_log_and_from_the_sheet() {
        for starts in [[0, 300, 700], [200, 500, 900]] {
            let (rip, model) = ripped(starts);
            let album = album();
            let names = names(&rip, &album);
            let about = About {
                album: Some(&album),
                cover: None,
                drive: &model,
                when: "2026-12-24 20:00",
            };
            let id = rip.toc.musicbrainz().unwrap();
            let text = log(&rip, &about, &names);
            assert_eq!(
                scanned(&rip, &names, "a.log", text),
                (id.clone(), Method::Log)
            );
            // A hidden track is a file more than the disc has tracks.
            if starts[0] == 0 {
                let text = cue(&rip, Some(&album), &names);
                assert_eq!(scanned(&rip, &names, "a.cue", text), (id, Method::Cue));
            }
        }
    }

    #[test]
    fn log_counts_one_of_a_thing_as_one() {
        let (mut rip, model) = ripped([0, 300, 700]);
        rip.times_away = 1;
        rip.options.offset = -1;
        rip.beyond_reach = 1;
        rip.tracks[0].proof.ctdb = 1;
        rip.tracks[1].proof.ctdb = 2;
        rip.tracks[1].reread = 1;
        for (track, doubtful) in rip.tracks.iter_mut().zip([0, 0, 1]) {
            track.doubtful = doubtful;
        }
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "",
        };
        let names = vec![String::new(); 3];
        let text = log(&rip, &about, &names);
        for line in [
            "Read offset       -1 sample\n",
            "Out of reach      1 sample at the disc's edge, left silent\n",
            "Drive lost        1 time, and resumed\n",
            "Result            1 track of 3 not certain\n",
            "CTDB          the same as 1 rip\n",
            "CTDB          the same as 2 rips\n",
            "Read          1 sector again and again\n",
            "In doubt      1 sector\n",
        ] {
            assert!(text.contains(line), "{line:?} is not in:\n{text}");
        }
    }

    #[test]
    fn album_in_the_making_is_kept_where_no_scan_looks() {
        let files = tempfile::tempdir().unwrap();
        let library = files.path().join("rips");
        let (mut rip, model) = ripped([0, 300, 700]);
        let album = album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "",
        };
        // A file is in the way of the album's folder, so it cannot be moved.
        fs::create_dir(&library).unwrap();
        fs::write(library.join("Orla Finch"), "").unwrap();
        assert!(write(&mut rip, &about, &library).is_err());
        assert_eq!(fs::read_dir(&library).unwrap().count(), 1);

        fs::remove_file(library.join("Orla Finch")).unwrap();
        let stage = Stage::new(&library).unwrap();
        assert_eq!(stage.path(), library.join(".ritornel-rip-0"));
        let place = write(&mut rip, &about, &library).unwrap();
        assert_eq!(place, library.join(folder(&rip, Some(&album))));
        assert_eq!(fs::read_dir(place).unwrap().count(), 5);

        // A folder that is not one of these stays, however old.
        fs::create_dir(library.join(".ripping")).unwrap();
        Stage::clear(&library, ABANDONED).unwrap();
        assert_eq!(fs::read_dir(&library).unwrap().count(), 3);
        Stage::clear(&library, Duration::ZERO).unwrap();
        assert!(!stage.path().exists());
        assert_eq!(fs::read_dir(&library).unwrap().count(), 2);
    }

    #[test]
    fn log_ends_a_data_track_where_the_audio_starts() {
        let (mut rip, model) = ripped([0, 300, 700]);
        rip.toc.entries[0].data = true;
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "",
        };
        let text = log(&rip, &about, &[]);
        assert!(text.contains(" 299   (data)\n"), "{text}");
    }

    #[test]
    fn sheet_puts_each_gap_at_the_end_of_the_file_before() {
        let (rip, _) = ripped([0, 300, 700]);
        let album = album();
        let text = cue(&rip, Some(&album), &names(&rip, &album));
        let from = text.find("FILE \"01").unwrap();
        let expected = "FILE \"01 Low-High.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Low/High\"\n    \
PERFORMER \"Orla Finch\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"...And Out\"\n    \
PERFORMER \"Orla Finch\"\n    FLAGS PRE\n    INDEX 00 00:03:00\nFILE \"02 _..And Out.flac\" WAVE\n    \
INDEX 01 00:00:00\n";
        assert!(text[from..].starts_with(expected), "{text}");
    }

    /// Every kind of block the encoder has: silence, tones it can predict,
    /// the two channels alike, and noise it cannot shrink.
    fn hard_to_encode() -> Vec<u8> {
        let tone = |n: u32, step: f32| ((n as f32 * step).sin() * 20_000.) as i16;
        let noise = |n: u32| (n.wrapping_mul(0x9E37_79B1) >> 7) as i16;
        (0..200_000_u32)
            .map(|n| match n / 40_000 {
                0 => (0, 0),
                1 => (tone(n, 0.05), tone(n, 0.031)),
                2 => (tone(n, 0.05), tone(n, 0.05)),
                3 => (noise(n), noise(n + 7)),
                _ => (if n % 2 == 0 { i16::MIN } else { i16::MAX }, 1),
            })
            // Not a whole number of blocks.
            .take(199_999)
            .flat_map(|(left, right)| [left.to_le_bytes(), right.to_le_bytes()].concat())
            .collect()
    }

    #[test]
    fn file_holds_its_audio_tags_and_cover() {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("a.flac");
        let audio = hard_to_encode();
        // The least a PNG can say of itself: 3 by 2 pixels.
        let png =
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02\x08\x02\0\0\0\x12\x16\xF1\x4D";
        let picture = Picture::new(PictureType::FrontCover, "", png.as_slice()).unwrap();
        let tags = [
            ("TITLE", "Ebb = Flow".to_owned()),
            ("ARTIST", "Orla".to_owned()),
            ("ARTIST", "Fin".to_owned()),
        ];
        encode(&audio, &tags, Some(&picture), &path).unwrap();
        assert_eq!(checksum(&path).unwrap(), crc32fast::hash(&audio));

        let read = flac_codec::metadata::BlockList::open(&path).unwrap();
        let comment = read.get::<flac_codec::metadata::VorbisComment>().unwrap();
        assert_eq!(comment.get("TITLE"), Some("Ebb = Flow"));
        assert_eq!(comment.all("ARTIST").collect::<Vec<_>>(), ["Orla", "Fin"]);
        assert_eq!(read.get::<Picture>(), Some(&picture));
    }

    #[test]
    fn file_that_does_not_read_back_is_an_error() {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("a.flac");
        encode(&hard_to_encode(), &[], None, &path).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        let sound = checksum(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x10;
        fs::write(&path, bytes).unwrap();
        assert!(checksum(&path).ok() != Some(sound));
    }

    #[test]
    fn folder_and_file_names_suit_every_system() {
        let (rip, _) = ripped([0, 300, 700]);
        let album = album();
        assert_eq!(
            folder(&rip, Some(&album)),
            Path::new("Orla Finch/Is It- 'Tides'_ (1999)/Disc 2")
        );
        assert_eq!(plain("Fin..."), "Fin");
        for device in ["Con", "aux.", "NUL.x", "Com1"] {
            assert!(plain(device).starts_with('_'), "{device}");
        }
        assert_eq!(plain("Confetti"), "Confetti");
        assert_eq!(plain(" . "), "_");
        assert!(plain(&"é".repeat(300)).len() <= 180);
    }
}
