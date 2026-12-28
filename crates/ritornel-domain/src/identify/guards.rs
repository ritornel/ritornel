//! Evidence that can hold an otherwise fitting album for confirmation.

use std::sync::LazyLock;

use regex_lite::Regex;

use super::*;

type Kinds = BTreeSet<&'static str>;

/// These distinctions guard automatic decisions. They do not change the
/// comparison shown when the listener picks an edition.
pub(super) fn kinds(name: &str) -> Kinds {
    let name = name
        .to_lowercase()
        .replace("re-record", "rerecord")
        .replace("re record", "rerecord");
    let mut kinds = Kinds::new();
    let mut words = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .peekable();
    while let Some(word) = words.next() {
        if let Some(kind) = names::version(word) {
            kinds.insert(kind);
            continue;
        }
        let kind = match word {
            "clean" | "censored" => "clean",
            "explicit" => "explicit",
            "dub" => "remix",
            "mix"
                if name.contains(['(', '['])
                    && !name.contains("original mix")
                    && !name.contains("album mix") =>
            {
                "remix"
            }
            "rerecorded" | "rerecording" | "rerecordings" => "rerecorded",
            "new" if words.peek() == Some(&"recording") => "rerecorded",
            _ if matches!(words.peek(), Some(&"ver" | &"version")) => match word {
                "jp" | "ja" | "japanese" | "japan" => "ja",
                "kr" | "ko" | "korean" | "korea" => "ko",
                "cn" | "zh" | "chinese" | "mandarin" => "zh",
                "cantonese" => "yue",
                "english" | "eng" | "en" => "en",
                "spanish" | "español" | "es" => "es",
                "french" | "fr" => "fr",
                "german" | "deutsche" | "de" => "de",
                "italian" | "it" => "it",
                "portuguese" | "pt" => "pt",
                _ => continue,
            },
            _ => continue,
        };
        kinds.insert(kind);
    }
    kinds
}

fn agrees(name: &str, credit: &str) -> bool {
    let (name, credit) = (plain(name), plain(credit));
    !is_placeholder(&credit)
        && (likeness_of(&name, &credit) >= 0.8
            || credit.chars().count() > 4 && name.contains(&credit))
}

// Tags may give the surname alone, initials, or a name in filing order.
// Compare whole words so a short surname cannot match part of a longer one.
fn same_writer(name: &str, writer: &str) -> bool {
    let words = |s: &str| {
        s.split(|c: char| !c.is_alphanumeric())
            .map(plain)
            .filter(|word| word.chars().count() > 1)
            .collect::<BTreeSet<_>>()
    };
    let (a, b) = (words(name), words(writer));
    !a.is_empty() && a == b
        || (a.is_subset(&b) || b.is_subset(&a))
            && a.intersection(&b).any(|word| word.chars().count() >= 4)
        || agrees(name, writer)
        || agrees(writer, name)
}

fn classical(title: &str) -> bool {
    static MARKER: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:op(?:us)?\.? *\d|bwv|k[v]?\.? *\d{2}|hob\.|d\.? *\d{3}|rv *\d|hwv|woo|",
            r"symphon|sinfon|sonat|concerto|konzert|quartet|quintet|allegro|allegretto|andante|",
            r"adagio|presto|largo|larghetto|minuet|scherzo|requiem|cantata|pr[eé]lude|fugue|",
            r"nocturne|[eé]tude|in [a-g](?:[ -](?:flat|sharp))? (?:major|minor)|",
            r"recitativ|aria\b|partita|intermezzo|rondo|[ivx]+[.:] +[a-z])"
        ))
        .ok()
    });
    MARKER.as_ref().is_some_and(|re| re.is_match(title))
}

impl Candidate {
    /// A subset kept by an older reader has no proof of what was omitted.
    pub fn missing_audio(&self) -> bool {
        self.edition_track_count.is_some()
            && (self.media.is_empty()
                || self
                    .media
                    .iter()
                    .enumerate()
                    .any(|(i, count)| *count == 0 && !self.non_audio.contains(&i)))
    }

    fn ordinary(&self) -> impl Iterator<Item = &CandidateTrack> {
        self.tracks.iter().filter(|track| !track.hidden)
    }

    fn versions_agree(&self, album: &Album, both_required: bool) -> bool {
        let ours: Kinds = album.names.iter().flat_map(|name| kinds(name)).collect();
        let theirs: Kinds = self
            .titles()
            .into_iter()
            .chain(self.disambiguation.as_deref())
            .chain(self.version_notes.iter().map(String::as_str))
            .flat_map(kinds)
            .collect();
        let conflict = |a, b| if both_required { a || b } else { a && b };
        if conflict(!ours.is_subset(&theirs), !theirs.is_subset(&ours)) {
            return false;
        }
        let all = both_required && self.tracks.len() == album.files.len();
        let tracks = self.tracks.iter().filter(|track| all || !track.hidden);
        let files = album.files.iter().filter(|file| all || !file.hidden);
        files.zip(tracks).all(|(file, track)| {
            let (mut a, mut b) = (kinds(&file.title), kinds(&track.title));
            if !both_required {
                a.extend(&ours);
                b.extend(&theirs);
            }
            !conflict(
                a.difference(&b).any(|kind| !theirs.contains(kind)),
                b.difference(&a).any(|kind| !ours.contains(kind)),
            )
        })
    }

    /// A physical rip cannot be a download-only edition.
    pub fn download_only(&self) -> bool {
        !self.formats.is_empty() && self.formats.iter().all(|format| format == "Digital Media")
    }

    /// What keeps a text match from attaching or relaxing another check.
    pub fn text_conflict(
        &self,
        album: &Album,
        performers: &[String],
        composers: &[String],
        limits: Limits<'_>,
    ) -> Option<Misfit> {
        self.conflict(album, performers, composers, &Said::new(album, limits.fit))
    }

    pub(super) fn conflict(
        &self,
        album: &Album,
        performers: &[String],
        composers: &[String],
        said: &Said,
    ) -> Option<Misfit> {
        if !self.versions_agree(album, true) {
            return Some(Misfit::Version);
        }
        let various = matches!(said.artist, search::Artist::Various)
            || self.artists.iter().any(|name| is_various(&plain(name)));
        if various {
            let all = self.tracks.len() == album.files.len();
            let tracks = self.tracks.iter().filter(|track| all || !track.hidden);
            let files = album.files.iter().filter(|file| all || !file.hidden);
            let count = files.clone().count();
            let matching = files
                .zip(tracks)
                .filter(|(file, track)| {
                    track
                        .artists
                        .iter()
                        .any(|credit| agrees(&file.artist, credit))
                })
                .count();
            if matching * 10 < count * 9 {
                return Some(Misfit::TrackArtists);
            }
        }
        let files = album.files.iter().filter(|file| !file.hidden);
        let count = files.clone().count();
        if files.filter(|file| classical(&file.title)).count() * 2 < count {
            return None;
        }
        let local = album
            .artists
            .iter()
            .chain(&album.names)
            .chain(performers)
            .chain(album.files.iter().map(|file| &file.artist));
        // A semicolon in a classical credit separates composers from
        // players. Without roles, use a leading composer credit unless
        // the tags or an ensemble name give us better evidence.
        let writers = self.composers.iter().chain(composers);
        let known = !self.composers.is_empty() || !composers.is_empty();
        let credited = self
            .artists
            .iter()
            .chain(self.ordinary().flat_map(|t| &t.artists));
        let performer = credited
            .filter(|name| !is_placeholder_artist(name))
            .any(|name| {
                if !local.clone().any(|of| agrees(of, name)) {
                    return false;
                }
                let lower = name.to_lowercase();
                let ensemble = [
                    "orchestra",
                    "ensemble",
                    "quartet",
                    "choir",
                    "philharmonic",
                    "strings",
                ]
                .iter()
                .any(|word| lower.contains(word));
                if ensemble {
                    return true;
                }
                if writers.clone().any(|of| same_writer(name, of)) {
                    return false;
                }
                let explicit = performers.iter().any(|of| agrees(of, name));
                // The first name also recurs in joint credits. Neither that
                // repetition nor a second spelling proves a performance.
                let later = self.artist.contains(name)
                    && self
                        .artists
                        .first()
                        .is_some_and(|lead| !same_writer(name, lead));
                explicit || self.artists.contains(name) && (known || later)
            });
        (!performer).then_some(Misfit::Performer)
    }

    /// A search may also turn up a boxed set under another title.
    pub fn contains_disc(&self, album: &Album, of: &Candidate, limits: Limits<'_>) -> bool {
        let same_artist = self.artists.iter().any(|name| {
            of.artists
                .iter()
                .any(|other| likeness_of(&plain(name), &plain(other)) >= limits.fit.artist)
        });
        if !same_artist || self.album == of.album {
            return false;
        }
        let files: Vec<_> = album.files.iter().filter(|f| !f.hidden).collect();
        self.media.len() > 1
            && (0..self.media.len()).any(|medium| {
                let tracks = self.places(medium).filter_map(|i| self.tracks.get(i));
                let tracks: Vec<_> = tracks.filter(|t| !t.hidden).collect();
                tracks.len() == files.len()
                    && tracks
                        .iter()
                        .zip(&files)
                        .filter(|(t, f)| {
                            same_title(&title_key(&f.title).0, &title_key(&t.title).0, limits.fit)
                        })
                        .count()
                        * 10
                        >= files.len() * 9
            })
    }

    /// Only the numbered tracks are vouched for by a disc ID. The engine
    /// checks their exact layout and rules out rivals separately.
    pub fn relaxed_names(&self, album: &Album, limits: Limits<'_>) -> bool {
        let files: Vec<_> = album.files.iter().filter(|f| !f.hidden).collect();
        let tracks: Vec<_> = self.ordinary().collect();
        if files.is_empty() || files.len() != tracks.len() || !self.versions_agree(album, false) {
            return false;
        }
        let fit = limits.fit;
        let said = Said::new(album, fit);
        let title = said.name_likeness(&self.titles(), fit) >= fit.album;
        let artist = said.artist_likeness(&self.artists) >= fit.artist;
        let mut explicit = album.artists.iter().filter(|a| !is_placeholder(&plain(a)));
        if !title
            && !explicit.any(|a| {
                self.artists.iter().any(|b| {
                    !is_placeholder(&plain(b)) && likeness_of(&plain(a), &plain(b)) >= fit.artist
                })
            })
        {
            return false;
        }
        let ours: Vec<_> = files.iter().map(|file| title_key(&file.title).0).collect();
        let theirs: Vec<_> = tracks
            .iter()
            .map(|track| title_key(&track.title).0)
            .collect();
        let matching = in_order(&ours, &theirs, |a, b| same_title(a, b, fit));
        let titles = matching as f64 >= fit.titles * files.len() as f64;
        [artist, title, titles]
            .into_iter()
            .filter(|yes| *yes)
            .count()
            >= 2
    }
}
