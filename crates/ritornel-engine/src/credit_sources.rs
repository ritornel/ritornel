//! What credits are fetched by: how a service's reply about a release is
//! kept, and which editions of an album are asked about at a service that
//! has several. It asks nobody itself. See "How credits are fetched" in
//! docs/internals/album-credits.md.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

pub use ritornel_catalog::artist_ids::RELEASE;
use ritornel_catalog::artist_ids::{ArtistReader, CreditedArtist};
pub use ritornel_catalog::credit_store::{
    Asked, Choice, Credited, Document, Matched, Said, Subject,
};
use ritornel_domain::identify::{Album, File, Identifier, Misfit, Policy, fit};
use ritornel_source::{CreditDescription, Details, Edition, ExternalId, Pressing, ReleaseCredits};

use crate::album_credits::identifier;
use crate::credit_format::{FORMAT, is_readable, read, read_artists, read_people, write};
use crate::credit_page::person_by;
use crate::identification::candidate;
use crate::{Error, LibraryStore};

/// The most releases that are asked about to choose an album's editions and to
/// fetch them, those that turn out to be of no use included.
pub const MOST_EDITIONS: usize = 8;

/// The largest document that is kept, as JSON. A database takes one of twice
/// this.
const MOST_BYTES: usize = 8 * 1024 * 1024;

/// The version of what makes the documents of a source now: of its reader and of
/// the stored format in one number, as a document is asked for again under
/// another of either.
pub fn version_of(of: &CreditDescription) -> u32 {
    of.reader_version * 1_000 + FORMAT
}

/// What the source of this key said about the release `asked`, to keep: by that
/// ID, and by the one that the reply carries where the source has joined it to
/// another. So neither is asked about again.
pub fn documents(
    source: &str,
    of: &CreditDescription,
    asked: &Identifier,
    said: Option<&ReleaseCredits>,
) -> Vec<Document> {
    let document = |id: Identifier, said: Said| Document {
        of: Subject {
            source: source.to_owned(),
            id,
        },
        snapshot: None,
        version: version_of(of),
        said,
    };
    let Some(release) = said else {
        return vec![document(asked.clone(), Said::Absent)];
    };
    let fits = |of: &ReleaseCredits| write(of).filter(|body| body.len() <= MOST_BYTES);
    // The details give way to the credits.
    let without = || ReleaseCredits {
        details: Details::default(),
        ..release.clone()
    };
    let Some(body) = fits(release).or_else(|| fits(&without())) else {
        return vec![document(asked.clone(), Said::Unreadable)];
    };
    let carried = Some(identifier(&release.edition)).filter(|id| id != asked);
    [asked.clone()]
        .into_iter()
        .chain(carried)
        .map(|id| document(id, Said::Found(body.clone())))
        .collect()
}

/// Stores documents, and gives nothing up for less that can still be read.
pub fn store(library: &LibraryStore, documents: Vec<Document>) -> Result<(), Error> {
    library.store_credit_documents(documents, is_readable)
}

/// What a document holds, if it is anything that this version can use.
pub fn credits_in(document: &Document) -> Option<ReleaseCredits> {
    match &document.said {
        Said::Found(body) => read(body),
        Said::Absent | Said::Unreadable => None,
    }
}

/// The catalog can read the release artists without depending on a source.
pub(crate) const ARTISTS: ArtistReader = ArtistReader {
    is_mbid: ritornel_source::is_mbid,
    is_placeholder: ritornel_source::is_placeholder,
    read: |body| {
        read_artists(body)
            .into_iter()
            .flatten()
            .map(|artist| {
                let mbid = artist
                    .ids
                    .iter()
                    .find_map(|id| id.mbid_of(crate::artwork::ARTIST));
                let placeholder = artist.placeholder
                    || mbid.as_deref().is_some_and(ritornel_source::is_placeholder);
                CreditedArtist {
                    name: artist.name,
                    own_name: artist.own_name,
                    placeholder,
                    mbid: mbid.filter(|_| !placeholder),
                }
            })
            .collect()
    },
    read_discogs: crate::artist_links::discogs_id_in,
    people: |body| read_people(body).filter_map(|id| person_by(&id)).collect(),
    members: crate::artist_links::members_in,
};

/// What is known of what is stored, for as many albums as are looked at.
#[derive(Debug, Default)]
pub struct Stored {
    /// What was asked about, each with a document. One that turned out to be
    /// damaged is not here, as if it had never been asked for.
    pub asked: BTreeMap<Subject, Asked>,
    /// The choices, by match and source, that do not hold by what was read since:
    /// an edition turned out to be another album, or a link that decided on them
    /// is damaged.
    pub refuted: BTreeSet<(Identifier, String)>,
}

impl Stored {
    /// An album's choice of this source, if it is usable: if every document that
    /// it names is stored, can be read, and is not another album, and so can each
    /// link that decided on it. Whatever goes by a choice asks here, so one that
    /// is not usable is the same to all of them: it is not there.
    pub fn usable<'a>(&self, album: &'a Matched, source: &str) -> Option<&'a Choice> {
        let choice = album.choices.get(source)?;
        let is_good = |id: &Identifier| {
            let of = Subject {
                source: source.to_owned(),
                id: id.clone(),
            };
            self.asked.contains_key(&of)
        };
        let of = (album.to.clone(), source.to_owned());
        let is_usable = !self.refuted.contains(&of) && choice.documents.iter().all(is_good);
        is_usable.then_some(choice)
    }
}

/// The releases of one source that a release links to, tested in that order up to
/// the first that is the same album.
#[derive(Debug, Clone, Default)]
pub struct Linked {
    /// That one, by the ID of its link.
    pub same: Option<(Identifier, ReleaseCredits)>,
    /// Those before it are other albums. Each is here by the ID of its link and
    /// by the one that its document carries.
    pub others: BTreeSet<Identifier>,
}

impl Linked {
    /// Tests the next one by its document.
    pub fn test(
        &mut self,
        release: &ReleaseCredits,
        link: Identifier,
        there: ReleaseCredits,
        policy: &Policy,
    ) -> Result<(), Misfit> {
        let fit = is_same_album(release, &there, policy);
        if fit.is_ok() {
            self.same = Some((link, there));
        } else {
            self.others.extend([link, identifier(&there.edition)]);
        }
        fit
    }

    /// Whether an edition is one of the other albums, by whatever ID it was asked
    /// for. `there` is what its document holds.
    pub fn rejects(&self, id: &Identifier, there: Option<&ReleaseCredits>) -> bool {
        let carried = there.map(|there| identifier(&there.edition));
        self.others.contains(id) || carried.is_some_and(|id| self.others.contains(&id))
    }
}

/// The ID as a service is asked by it.
pub fn external(id: &Identifier) -> ExternalId {
    ExternalId::new(&id.scheme, &id.value)
}

/// Whether `other`, which `release` is linked to at another service, is the
/// same album. Only lengths have the tolerance of an ID. A length that either
/// does not give says nothing against it.
///
/// The files themselves are not compared. What is fetched belongs to the
/// release and not to one copy of it, and a copy may miss a track today.
pub fn is_same_album(
    release: &ReleaseCredits,
    other: &ReleaseCredits,
    policy: &Policy,
) -> Result<(), Misfit> {
    let mut release = candidate(release, None);
    let other = candidate(other, None);
    let files = other.tracks.into_iter().map(|track| File {
        title: track.title,
        artist: String::new(),
        length_ms: track.length_ms,
        ..File::default()
    });
    let mut album = Album {
        names: vec![other.title],
        artists: other.artists,
        files: files.collect(),
    };
    // Hidden tracks are compared only when there is a file for each.
    let shown = release.tracks.iter().filter(|track| !track.hidden).count();
    let with_hidden = shown != album.files.len();
    let compared = release.tracks.iter_mut();
    let compared = compared.filter(|track| with_hidden || !track.hidden);
    for (track, file) in compared.zip(&mut album.files) {
        let either = track.length_ms.or(file.length_ms);
        track.length_ms = track.length_ms.or(either);
        file.length_ms = file.length_ms.or(either);
    }
    // What neither gives is alike, whatever it is.
    let lengths = release.tracks.iter_mut().map(|track| &mut track.length_ms);
    let lengths = lengths.chain(album.files.iter_mut().map(|file| &mut file.length_ms));
    for length in lengths {
        length.get_or_insert(1);
    }
    fit(&album, &release, policy.link_limits()).map(drop)
}

/// All the editions of an album, those most like `like` first, which are those
/// with the most of its format, its country and its year. Of those that are
/// alike, the oldest come first.
pub fn most_alike(mut all: Vec<Edition>, like: &Pressing) -> Vec<Identifier> {
    all.sort_by_cached_key(|of| {
        let year = of.pressing.year;
        let id = (of.id.value.len(), of.id.value.clone());
        (Reverse(alike(&of.pressing, like)), year.is_none(), year, id)
    });
    all.iter().map(|of| identifier(&of.id)).collect()
}

/// How many of format, country and year two pressings share.
fn alike(a: &Pressing, b: &Pressing) -> usize {
    let format = a.formats.iter().any(|a| {
        let b = b.formats.iter().map(|of| medium(of));
        b.into_iter().any(|b| b == medium(a))
    });
    let country = a.country.as_deref().map(country);
    let same = [
        format,
        country.is_some() && country == b.country.as_deref().map(self::country),
        a.year.is_some() && a.year == b.year,
    ];
    same.into_iter().filter(|same| *same).count()
}

/// What [`medium`] calls a cassette.
pub(crate) const CASSETTE: &str = "cassette";

/// What a format is on, as services name it: `12" Vinyl` is vinyl.
pub(crate) fn medium(format: &str) -> String {
    let format = format.to_ascii_lowercase();
    let kinds = [
        ("vinyl", "vinyl"),
        ("cassette", CASSETTE),
        ("digital", "file"),
        ("file", "file"),
        ("cd", "cd"),
    ];
    let kind = kinds.into_iter().find(|(part, _)| format.contains(part));
    kind.map_or(format, |(_, kind)| kind.to_owned())
}

/// The name of a country or region that one service names and another gives the
/// code of. Those that are not here are alike only when they are written alike.
fn country(name: &str) -> &str {
    match name {
        "AU" => "Australia",
        "BR" => "Brazil",
        "CA" => "Canada",
        "DE" => "Germany",
        "ES" => "Spain",
        "FR" => "France",
        "GB" => "UK",
        "IT" => "Italy",
        "JP" => "Japan",
        "NL" => "Netherlands",
        "SE" => "Sweden",
        "XE" => "Europe",
        "XW" => "Worldwide",
        name => name,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_source::{Contributor, Evidence, Track, TrackKind};

    use super::*;

    const EDITIONS: CreditDescription = CreditDescription {
        evidence: Evidence::Editions,
        supplies: &[],
        reader_version: 7,
    };

    fn pressing(format: &str, country: &str, year: u16) -> Pressing {
        let formats = [format.to_owned()].into_iter().filter(|of| !of.is_empty());
        Pressing::new(formats, Some(country.to_owned()), Some(year))
    }

    fn release(id: &str, title: &str, lengths: &[Option<u64>]) -> ReleaseCredits {
        let track = |(title, length): (&str, &Option<u64>)| Track {
            title: title.to_owned(),
            length: length.map(Duration::from_secs),
            kind: TrackKind::Ordinary,
            recording: None,
        };
        let titles = ["Paper Tides", "Low Sun", "Static", "Relay"];
        let artist = Contributor {
            name: "Moss Arcade".to_owned(),
            own_name: None,
            ids: Vec::new(),
            placeholder: false,
        };
        ReleaseCredits {
            edition: ExternalId::new("tin:release", id),
            album: None,
            title: title.to_owned(),
            album_title: None,
            version_notes: Vec::new(),
            disambiguation: None,
            artists: vec![artist.clone()],
            album_artists: vec![artist],
            pressing: Pressing::default(),
            tracks: titles.into_iter().zip(lengths).map(track).collect(),
            disc_tracks: Vec::new(),
            credits: Vec::new(),
            links: Vec::new(),
            details: ritornel_source::Details::default(),
        }
    }

    const LENGTHS: [Option<u64>; 3] = [Some(181), Some(200), Some(95)];

    fn id(value: &str) -> Identifier {
        identifier(&ExternalId::new("tin:release", value))
    }

    /// A release is stored without its details when they are too much for it, and
    /// is not when it is too large itself.
    #[test]
    fn details_give_way_to_the_credits() {
        let plain = release("1", "Tin Weather", &LENGTHS);
        let kept = |said: &ReleaseCredits| {
            let [document] = &documents("tin", &EDITIONS, &id("1"), Some(said))[..] else {
                panic!("not one document");
            };
            credits_in(document)
        };
        let mut said = plain.clone();
        said.details.genres = vec!["Rock".to_owned()];
        assert_eq!(kept(&said), Some(said.clone()));
        said.details.styles = vec!["S".repeat(MOST_BYTES)];
        assert_eq!(kept(&said), Some(plain));
        said.title = "T".repeat(MOST_BYTES);
        assert_eq!(kept(&said), None);
    }

    /// Neither the one that was asked about nor the one it became is asked about
    /// again.
    #[test]
    fn merged_release_is_kept_by_both_ids() {
        let said = release("2", "Tin Weather", &LENGTHS);
        let kept = documents("tin", &EDITIONS, &id("1"), Some(&said));
        let ids: Vec<&str> = kept.iter().map(|of| of.of.id.value.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        for document in &kept {
            assert_eq!(
                (document.of.source.as_str(), document.version),
                ("tin", 7_001)
            );
            assert_eq!(credits_in(document).as_ref(), Some(&said));
        }
        assert_eq!(documents("tin", &EDITIONS, &id("2"), Some(&said)).len(), 1);
        let none = documents("tin", &EDITIONS, &id("1"), None);
        assert_eq!((none.len(), &none[0].said), (1, &Said::Absent));
        assert_eq!(credits_in(&none[0]), None);
        let of_another_form = Document {
            said: Said::Found("{}".to_owned()),
            ..none[0].clone()
        };
        assert_eq!(credits_in(&of_another_form), None);
    }

    #[test]
    fn document_has_a_largest_size() {
        let said = release("1", &"T".repeat(8 * 1024 * 1024), &LENGTHS);
        let kept = documents("tin", &EDITIONS, &id("1"), Some(&said));
        assert_eq!((kept.len(), &kept[0].said), (1, &Said::Unreadable));
    }

    #[test]
    fn linked_release_is_the_album_or_it_is_not() {
        let policy = Policy::shipped().unwrap();
        let ours = release("1", "Tin Weather", &LENGTHS);
        let test = |title, lengths: &[Option<u64>]| {
            is_same_album(&ours, &release("2", title, lengths), &policy)
        };
        assert_eq!(test("Tin Weather", &LENGTHS), Ok(()));
        // A length that is not given says nothing.
        assert_eq!(test("Tin Weather", &[None, Some(200), None]), Ok(()));
        assert_eq!(
            test("Tin Weather", &[None, Some(210), None]),
            Err(Misfit::Lengths)
        );
        let longer = [Some(181), Some(200), Some(95), Some(30)];
        assert_eq!(test("Tin Weather", &longer), Err(Misfit::TrackCount));
        assert_eq!(test("Copper Hours", &LENGTHS), Err(Misfit::Album));
        assert_eq!(test("Tin Weather (Live)", &LENGTHS), Err(Misfit::Version));
        // Nor does one that the release itself lacks, with or without the other.
        for theirs in [LENGTHS, [None, Some(200), Some(95)]] {
            let ours = release("1", "Tin Weather", &[None, Some(200), Some(95)]);
            let theirs = release("2", "Tin Weather", &theirs);
            assert_eq!(is_same_album(&ours, &theirs, &policy), Ok(()));
        }
    }

    #[test]
    fn direct_link_relaxes_only_lengths() {
        let policy = Policy::shipped().unwrap();
        let ours = release("1", "Tin Weather", &LENGTHS);
        let mut linked = release("2", "Tin Weather", &LENGTHS);
        let test = |other: &ReleaseCredits| is_same_album(&ours, other, &policy);
        linked.tracks[0].length = Some(Duration::from_millis(185_300));
        assert_eq!(test(&linked), Ok(()));
        linked.tracks[2].length = Some(Duration::from_secs(160));
        assert_eq!(test(&linked), Ok(()));
        let mut long = linked.clone();
        long.tracks[0].length = Some(Duration::from_secs(190));
        assert_eq!(test(&long), Err(Misfit::Lengths));
        let mut short = linked.clone();
        short.tracks.pop();
        assert_eq!(test(&short), Err(Misfit::TrackCount));
        let mut other = linked.clone();
        other.tracks[0].title = "Signal Lantern".to_owned();
        assert_eq!(test(&other), Err(Misfit::Titles));
        for note in ["Live", "Acoustic", "Remix"] {
            linked.title = format!("Tin Weather ({note})");
            assert_eq!(test(&linked), Err(Misfit::Version), "{note}");
        }
        for note in ["Live", "Acoustic", "Remix", "Instrumental", "A Cappella"] {
            let mark = |track: &mut Track, seconds| {
                track.title.push_str(&format!(" ({note})"));
                *track.length.as_mut().unwrap() += Duration::from_secs(seconds);
            };
            let mut all = release("2", "Tin Weather", &LENGTHS);
            for track in &mut all.tracks {
                mark(track, 7);
            }
            assert_eq!(test(&all), Err(Misfit::Titles), "{note}");
            let mut last = release("2", "Tin Weather", &LENGTHS);
            mark(last.tracks.last_mut().unwrap(), 900);
            assert_eq!(test(&last), Err(Misfit::Titles), "{note}");
        }
        linked.title = "Copper Hours".to_owned();
        assert_eq!(test(&linked), Err(Misfit::Album));
    }

    /// A hidden track counts when the other release lists it too.
    #[test]
    fn hidden_track_may_be_listed_or_not() {
        let policy = Policy::shipped().unwrap();
        let mut ours = release("1", "Tin Weather", &[Some(30), Some(181), None, Some(95)]);
        ours.tracks[0].kind = TrackKind::Pregap;
        let mut theirs = release("2", "Tin Weather", &[Some(30), Some(181), Some(200), None]);
        assert_eq!(is_same_album(&ours, &theirs, &policy), Ok(()));
        theirs.tracks.remove(0);
        assert_eq!(is_same_album(&ours, &theirs, &policy), Ok(()));
        ours.tracks[0].length = None;
        assert_eq!(is_same_album(&ours, &theirs, &policy), Ok(()));
    }

    #[test]
    fn editions_most_like_the_release_come_first_and_then_the_oldest() {
        let all = [
            ("1", pressing("Cassette", "Italy", 1990)),
            ("2", pressing("Cassette", "Italy", 1986)),
            ("3", pressing("CD", "UK", 2001)),
            ("4", pressing("Vinyl", "UK", 1987)),
            ("5", pressing("Vinyl", "Japan", 1999)),
            ("6", Pressing::default()),
            ("7", pressing("Vinyl", "US", 1987)),
        ];
        let all = all.map(|(value, pressing)| Edition {
            id: ExternalId::new("tin:release", value),
            pressing,
        });
        let ordered = most_alike(all.to_vec(), &pressing("Vinyl", "UK", 1987));
        assert_eq!(ordered, ["4", "7", "5", "3", "2", "1", "6"].map(id));
    }

    /// One service has codes and sizes where the other has names.
    #[test]
    fn pressings_are_alike_across_services() {
        let like = pressing("12\" Vinyl", "GB", 1987);
        assert_eq!(alike(&pressing("Vinyl", "UK", 1987), &like), 3);
        assert_eq!(alike(&pressing("File", "US", 1987), &like), 1);
        let digital = pressing("Digital Media", "XW", 2010);
        assert_eq!(alike(&pressing("File", "Worldwide", 2011), &digital), 2);
        // What neither knows is nothing that they share.
        assert_eq!(alike(&Pressing::default(), &Pressing::default()), 0);
    }
}
