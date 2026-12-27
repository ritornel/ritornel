//! What an album's covers are looked for by, from what the library and the
//! credits have stored of it. It asks nobody itself. See "Which cover comes
//! first" in docs/internals/plugins.md.

use std::sync::Arc;

pub use ritornel_catalog::artwork_store::{AskedBy, CoverAnswer, CoverOffer, OfferId};
pub use ritornel_domain::artwork::KeyKind;
use ritornel_domain::artwork::{Answer, CoverPolicy, Key, Picture};
use ritornel_domain::identify::Identifier;
use ritornel_source::{PictureKey, PictureOffer, PictureSource, ReleaseCredits};

use crate::credit_sources::{CASSETTE, Choice, Document, credits_in, external, medium};
use crate::identification::together;

/// An album, as far as its covers are looked for by it.
#[derive(Debug, Clone, Default)]
pub struct AlbumCoverInput<'a> {
    /// Its artist, as the library shows it. May be empty.
    pub artist: &'a str,
    /// Its title, as the library shows it. May be empty.
    pub title: &'a str,
    /// Its match in force. A suggestion is none.
    pub matched: Option<MatchedAlbum<'a>>,
}

/// The match of an album.
#[derive(Debug, Clone, Default)]
pub struct MatchedAlbum<'a> {
    /// The release, unless it is matched to an album alone.
    pub edition: Option<&'a Identifier>,
    /// The album that this is an edition of. Where it is not given, it is the one
    /// that the stored release names.
    pub album: Option<&'a Identifier>,
    /// What is stored of the release, if anything is.
    pub release: Option<&'a ReleaseCredits>,
    /// The releases at other services that it links to.
    pub linked: &'a [LinkedRelease],
}

/// A release at another service that a match links to, and that was found to be
/// the same album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedRelease {
    source: String,
    release: ReleaseCredits,
}

impl LinkedRelease {
    /// The one in this document, if it can be read and the choice, which has to be
    /// [usable](crate::credit_sources::Stored::usable), names it as linked. An
    /// edition that is chosen from a list of the album's is not: nothing says
    /// that it is the release that the album is matched to.
    pub fn of(choice: &Choice, document: &Document) -> Option<Self> {
        // Reading a document is work, so this comes first.
        if choice.linked.as_ref() != Some(&document.of.id) {
            return None;
        }
        let release = credits_in(document)?;
        Some(Self {
            source: document.of.source.clone(),
            release,
        })
    }
}

/// One way to look for an album's covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverKey {
    /// It, as the policy sees it.
    pub key: Key,
    /// What the source is asked by, or found its pictures by.
    pub by: PictureKey,
    /// The pictures that the source told of already, for a key that it is not
    /// asked by. There may be none.
    pub told: Option<Vec<PictureOffer>>,
}

impl CoverKey {
    /// What is known by it as long as nothing is stored of it. A source that told
    /// of no pictures has none as of now, and is not to be asked.
    pub fn first_answer(&self, now_ms: i64) -> Answer {
        match self.told.as_deref() {
            None => Answer::Unasked,
            Some([]) => Answer::NotThere { at_ms: now_ms },
            Some(offers) => Answer::There(vec![Picture::Pending; offers.len()]),
        }
    }
}

/// The keys that an album has for these sources, in the order of the policy. One
/// that its source would refuse is not among them.
pub fn cover_keys(
    album: &AlbumCoverInput<'_>,
    policy: &CoverPolicy,
    sources: &[Arc<dyn PictureSource>],
) -> Vec<CoverKey> {
    let keys = policy.rules().filter_map(|rule| {
        let mut sources = sources.iter();
        let source = sources.find(|of| of.description().key == rule.source)?;
        album.key(rule.kind, source.as_ref())
    });
    keys.collect()
}

impl AlbumCoverInput<'_> {
    fn key(&self, kind: KeyKind, source: &dyn PictureSource) -> Option<CoverKey> {
        let name = source.description().key;
        let matched = self.matched.as_ref();
        // The release that the key names, where it names one.
        let (by, names, told) = match kind {
            KeyKind::Release => {
                let id = matched?.edition?;
                (PictureKey::Id(external(id)), matched?.release, None)
            }
            // Its covers may be of any edition.
            KeyKind::ReleaseGroup => {
                let matched = matched?;
                let stored = || matched.release?.album.clone();
                let id = matched.album.map(external).or_else(stored)?;
                (PictureKey::Id(id), None, None)
            }
            // It is the barcode of that one release, so a cassette's finds the
            // cover of a cassette.
            KeyKind::Barcode => {
                let release = matched?.release?;
                let barcode = stated(release.details.barcode.as_deref()?)?;
                let artist = stated(&together(&release.artists))?;
                let title = stated(&release.title)?;
                let by = PictureKey::Barcode {
                    barcode,
                    artist,
                    title,
                };
                (by, Some(release), None)
            }
            KeyKind::Names => {
                let (artist, title) = (stated(self.artist)?, stated(self.title)?);
                (PictureKey::Names { artist, title }, None, None)
            }
            KeyKind::LinkedRelease => {
                let mut linked = matched?.linked.iter();
                let release = &linked.find(|of| of.source == name)?.release;
                let told = source.offers_in(release);
                let by = PictureKey::Id(release.edition.clone());
                (by, Some(release), Some(told))
            }
        };
        let is_usable = told.is_some() || source.takes(&by);
        is_usable.then(|| CoverKey {
            key: Key {
                source: name.to_owned(),
                kind,
                cassette_only: names.is_some_and(|of| is_all_cassette(&of.details.media)),
            },
            by,
            told,
        })
    }
}

/// A text without the space around it, unless that is all there is.
fn stated(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Whether every medium of a release is stated to be a cassette, of any kind. One
/// without a stated format may be anything, and so may a release without media.
pub fn is_all_cassette(media: &[Option<String>]) -> bool {
    let is_cassette = |of: &Option<String>| of.as_deref().is_some_and(|of| medium(of) == CASSETTE);
    !media.is_empty() && media.iter().all(is_cassette)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_domain::artwork::{Asked, NextStep};
    use ritornel_source::{
        BoxFuture, Contributor, CreditDescription, Description, Details, Download, Error, Evidence,
        ExternalId, PictureKind, Pressing, Priority,
    };

    use super::*;
    use crate::credit_sources::documents;

    const NOW: i64 = 1_900_000_000_000;

    /// A source that takes some keys and tells of the pictures in credits.
    #[derive(Debug)]
    struct Fake(Description, fn(&PictureKey) -> bool);

    impl PictureSource for Fake {
        fn description(&self) -> &Description {
            &self.0
        }

        fn takes(&self, key: &PictureKey) -> bool {
            (self.1)(key)
        }

        fn offers<'a>(
            &'a self,
            _key: &'a PictureKey,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<Vec<PictureOffer>, Error>> {
            Box::pin(async { panic!("asked for a cover") })
        }

        fn offers_in(&self, release: &ReleaseCredits) -> Vec<PictureOffer> {
            let pictures = release.details.pictures.iter();
            let offers = pictures.map(|picture| PictureOffer {
                kind: PictureKind::AlbumCover,
                found_by: PictureKey::Id(release.edition.clone()),
                reference: picture.address.clone(),
                address: picture.address.clone(),
                size: None,
                credit: None,
            });
            offers.collect()
        }

        fn download<'a>(
            &'a self,
            _offer: &'a PictureOffer,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<Option<Download>, Error>> {
            Box::pin(async { panic!("asked for a picture") })
        }
    }

    fn source(key: &'static str, takes: fn(&PictureKey) -> bool) -> Arc<dyn PictureSource> {
        let description = Description {
            key,
            name: key,
            pace: Duration::ZERO,
            concurrency: 1,
            backoff: &[],
        };
        Arc::new(Fake(description, takes))
    }

    /// The three that the policy names.
    fn sources() -> Vec<Arc<dyn PictureSource>> {
        vec![
            source("discogs", |_| false),
            source("itunes", |key| !matches!(key, PictureKey::Id(_))),
            source(
                "coverartarchive",
                |key| matches!(key, PictureKey::Id(id) if id.scheme.starts_with("musicbrainz:")),
            ),
        ]
    }

    fn id(scheme: &str, value: &str) -> Identifier {
        Identifier {
            scheme: scheme.to_owned(),
            value: value.to_owned(),
        }
    }

    fn media<const N: usize>(formats: [Option<&str>; N]) -> Vec<Option<String>> {
        formats.map(|of| of.map(str::to_owned)).to_vec()
    }

    fn release(scheme: &str, details: Details) -> ReleaseCredits {
        let artist = |name: &str| Contributor {
            name: name.to_owned(),
            own_name: None,
            ids: Vec::new(),
            placeholder: false,
        };
        ReleaseCredits {
            edition: ExternalId::new(scheme, "1"),
            album: None,
            title: "Tin Weather (Reissue)".to_owned(),
            album_title: None,
            version_notes: Vec::new(),
            artists: vec![artist("Moss Arcade"), artist("Ada Quill")],
            album_artists: Vec::new(),
            pressing: Pressing::default(),
            tracks: Vec::new(),
            credits: Vec::new(),
            links: Vec::new(),
            details,
        }
    }

    fn matched(formats: &[Option<String>]) -> ReleaseCredits {
        let details = Details {
            barcode: Some(" 700000000012 ".to_owned()),
            media: formats.to_vec(),
            ..Details::default()
        };
        release("musicbrainz:release", details)
    }

    /// The release that the match links to, as credits store it and read it.
    fn linked(formats: &[Option<String>], pictures: usize) -> Option<LinkedRelease> {
        let picture = |number| ritornel_source::Picture {
            address: format!("https://pictures.invalid/{number}.jpg"),
            width: 600,
            height: 600,
            is_primary: false,
        };
        let details = Details {
            media: formats.to_vec(),
            pictures: (0..pictures).map(picture).collect(),
            ..Details::default()
        };
        let release = release("discogs:release", details);
        let of = id("discogs:release", "1");
        LinkedRelease::of(&choice(Some(&of)), &document(&of, Some(&release)))
    }

    fn choice(linked: Option<&Identifier>) -> Choice {
        Choice {
            documents: vec![id("discogs:release", "1"), id("discogs:release", "2")],
            linked: linked.cloned(),
            basis: String::new(),
        }
    }

    fn document(of: &Identifier, said: Option<&ReleaseCredits>) -> Document {
        let description = CreditDescription {
            evidence: Evidence::Editions,
            supplies: &[],
            reader_version: 1,
        };
        documents("discogs", &description, of, said).swap_remove(0)
    }

    /// The keys of an album with a full match, changed by `change`.
    fn keys_of(
        formats: &[Option<String>],
        linked: &[LinkedRelease],
        change: impl Fn(&mut AlbumCoverInput<'_>),
    ) -> Vec<CoverKey> {
        let (edition, album) = (
            id("musicbrainz:release", "1"),
            id("musicbrainz:release-group", "2"),
        );
        let release = matched(formats);
        let mut input = AlbumCoverInput {
            artist: " Moss Arcade ",
            title: "Tin Weather",
            matched: Some(MatchedAlbum {
                edition: Some(&edition),
                album: Some(&album),
                release: Some(&release),
                linked,
            }),
        };
        change(&mut input);
        cover_keys(&input, &CoverPolicy::shipped().unwrap(), &sources())
    }

    fn names(keys: &[CoverKey]) -> Vec<&'static str> {
        keys.iter().map(|of| of.key.kind.name()).collect()
    }

    fn cassettes(keys: &[CoverKey]) -> Vec<&'static str> {
        let cassettes = keys.iter().filter(|of| of.key.cassette_only);
        cassettes.map(|of| of.key.kind.name()).collect()
    }

    fn cd() -> Vec<Option<String>> {
        media([Some("CD")])
    }

    #[test]
    fn matched_album_has_every_key() {
        let linked = linked(&cd(), 1).unwrap();
        let keys = keys_of(&cd(), std::slice::from_ref(&linked), |_| ());
        let found: Vec<_> = keys
            .iter()
            .map(|of| (of.key.source.as_str(), &of.by, of.told.is_some()))
            .collect();
        let by_id = |scheme, value| PictureKey::Id(ExternalId::new(scheme, value));
        let barcode = PictureKey::Barcode {
            barcode: "700000000012".to_owned(),
            artist: "Moss Arcade & Ada Quill".to_owned(),
            title: "Tin Weather (Reissue)".to_owned(),
        };
        let by_names = PictureKey::Names {
            artist: "Moss Arcade".to_owned(),
            title: "Tin Weather".to_owned(),
        };
        let expected = [
            ("coverartarchive", &by_id("musicbrainz:release", "1"), false),
            (
                "coverartarchive",
                &by_id("musicbrainz:release-group", "2"),
                false,
            ),
            ("itunes", &barcode, false),
            ("itunes", &by_names, false),
            ("discogs", &by_id("discogs:release", "1"), true),
        ];
        assert_eq!(found, expected);
        assert_eq!(cassettes(&keys), [""; 0]);
    }

    #[test]
    fn unmatched_album_is_looked_for_by_names_alone() {
        let keys = keys_of(&cd(), &[], |album| album.matched = None);
        assert_eq!(names(&keys), ["names"]);
        assert!(!keys[0].key.kind.depends_on_match());
    }

    #[test]
    fn names_need_an_artist_and_a_title() {
        for (artist, title) in [("", "Tin Weather"), ("Moss Arcade", " \t"), ("", "")] {
            let keys = keys_of(&cd(), &[], |album| {
                (album.artist, album.title) = (artist, title);
            });
            let left = ["release", "release_group", "barcode"];
            assert_eq!(names(&keys), left, "{artist:?} {title:?}");
        }
    }

    #[test]
    fn match_gives_the_keys_that_it_has() {
        let of = |change: fn(&mut MatchedAlbum<'_>)| {
            let keys = keys_of(&cd(), &[], |album| {
                change(album.matched.as_mut().unwrap());
            });
            names(&keys)
        };
        let nothing_stored = of(|of| of.release = None);
        assert_eq!(nothing_stored, ["release", "release_group", "names"]);
        let album_alone = of(|of| (of.edition, of.release) = (None, None));
        assert_eq!(album_alone, ["release_group", "names"]);
        assert_eq!(of(|of| of.album = None), ["release", "barcode", "names"]);
    }

    #[test]
    fn release_group_can_come_from_the_stored_release() {
        let mut release = matched(&cd());
        release.album = Some(ExternalId::new("musicbrainz:release-group", "3"));
        let given = id("musicbrainz:release-group", "2");
        for (album, value) in [(None, "3"), (Some(&given), "2")] {
            let input = AlbumCoverInput {
                matched: Some(MatchedAlbum {
                    album,
                    release: Some(&release),
                    ..MatchedAlbum::default()
                }),
                ..AlbumCoverInput::default()
            };
            let keys = cover_keys(&input, &CoverPolicy::shipped().unwrap(), &sources());
            assert_eq!(names(&keys), ["release_group", "barcode"]);
            let by = ExternalId::new("musicbrainz:release-group", value);
            assert_eq!(keys[0].by, PictureKey::Id(by));
        }
    }

    #[test]
    fn barcode_needs_its_release_named() {
        let has_one = |change: fn(&mut ReleaseCredits)| {
            let mut release = matched(&cd());
            change(&mut release);
            let input = AlbumCoverInput {
                matched: Some(MatchedAlbum {
                    release: Some(&release),
                    ..MatchedAlbum::default()
                }),
                ..AlbumCoverInput::default()
            };
            let keys = cover_keys(&input, &CoverPolicy::shipped().unwrap(), &sources());
            names(&keys) == ["barcode"]
        };
        assert!(has_one(|_| ()));
        assert!(!has_one(|of| of.details.barcode = None));
        assert!(!has_one(|of| of.details.barcode = Some(" ".to_owned())));
        assert!(!has_one(|of| of.artists.clear()));
        assert!(!has_one(|of| of.title.clear()));
    }

    #[test]
    fn key_needs_a_source_that_takes_it() {
        let linked = [linked(&cd(), 1).unwrap()];
        let (edition, album) = (id("tin:release", "1"), id("tin:album", "2"));
        let elsewhere = MatchedAlbum {
            edition: Some(&edition),
            album: Some(&album),
            linked: &linked,
            ..MatchedAlbum::default()
        };
        let input = AlbumCoverInput {
            matched: Some(elsewhere),
            artist: "Moss Arcade",
            title: "Tin Weather",
        };
        let policy = CoverPolicy::shipped().unwrap();
        let of = |sources: &[_]| names(&cover_keys(&input, &policy, sources));
        assert_eq!(of(&sources()), ["names", "linked_release"]);
        // One that the settings turn off is not given.
        assert_eq!(of(&sources()[1..]), ["names"]);
        assert_eq!(of(&sources()[..1]), ["linked_release"]);
        assert_eq!(of(&[source("itunes", |_| false)]), [""; 0]);
    }

    #[test]
    fn linked_release_is_the_one_that_the_choice_says() {
        let of = id("discogs:release", "1");
        let found = document(&of, Some(&release("discogs:release", Details::default())));
        assert!(LinkedRelease::of(&choice(Some(&of)), &found).is_some());
        // The album is linked to a master alone: its editions come from a list.
        assert_eq!(LinkedRelease::of(&choice(None), &found), None);
        let other = id("discogs:release", "2");
        assert_eq!(LinkedRelease::of(&choice(Some(&other)), &found), None);
        let absent = document(&of, None);
        assert_eq!(LinkedRelease::of(&choice(Some(&of)), &absent), None);
    }

    #[test]
    fn linked_release_is_never_asked_about() {
        let policy = CoverPolicy::shipped().unwrap();
        for (pictures, answer, step) in [
            (0, Answer::NotThere { at_ms: NOW }, NextStep::Done(None)),
            (
                2,
                Answer::There(vec![Picture::Pending; 2]),
                NextStep::Download(ritornel_domain::artwork::At { key: 0, offer: 0 }),
            ),
        ] {
            let linked = [linked(&cd(), pictures).unwrap()];
            let mut keys = keys_of(&cd(), &linked, |_| ());
            for key in &keys[..4] {
                assert_eq!(key.first_answer(NOW), Answer::Unasked);
            }
            let key = keys.pop().unwrap();
            let told = key.told.as_ref().unwrap();
            assert_eq!(told.len(), pictures);
            assert!(told.iter().all(|offer| offer.found_by == key.by));
            assert_eq!(key.first_answer(NOW), answer);
            let asked = Asked {
                answer: key.first_answer(NOW),
                key: key.key,
            };
            assert_eq!(policy.next_step(&[asked], NOW), step);
        }
    }

    #[test]
    fn cassette_is_told_by_the_release_that_a_key_names() {
        let tape = media([Some("Cassette"), Some("Cassette")]);
        let of = |ours: &[_], theirs: &[_]| {
            cassettes(&keys_of(ours, &[linked(theirs, 1).unwrap()], |_| ()))
        };
        assert_eq!(of(&tape, &cd()), ["release", "barcode"]);
        assert_eq!(of(&cd(), &tape), ["linked_release"]);
        assert_eq!(of(&tape, &tape), ["release", "barcode", "linked_release"]);
    }

    #[test]
    fn release_is_all_cassettes_when_each_medium_is_stated_to_be() {
        for of in [
            media([Some("Cassette")]),
            media([Some("Cassette"), Some("Microcassette")]),
            media([Some("cassette")]),
        ] {
            assert!(is_all_cassette(&of), "{of:?}");
        }
        for of in [
            media([]),
            media([None]),
            media([Some("")]),
            media([Some("CD")]),
            media([Some("Cassette"), None]),
            media([Some("CD"), Some("Cassette")]),
            media([Some("Cassette"), Some("12\" Vinyl")]),
        ] {
            assert!(!is_all_cassette(&of), "{of:?}");
        }
    }
}
