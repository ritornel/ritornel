//! What the pictures of an album, an artist or somebody credited are looked for by, from what the
//! library and the credits have stored of them. It asks nobody itself. See "Which cover comes
//! first" in docs/internals/plugins.md.

use std::sync::Arc;

pub use ritornel_catalog::artwork_decisions::{
    ArtworkChoices, ChosenPicture, MissingPick, NewChoice, PickedPicture, Shows, StoredPicture,
};
pub use ritornel_catalog::artwork_store::{
    ARTIST, ArtworkAnswer, ArtworkOf, ArtworkOffer, ArtworkRecord, AskedBy, CoverMatch,
    DISCOGS_ARTIST, KnownBy, OfferId, PersonId, ShownPicture, StoredAnswer, StoredLinks,
    StoredOffer, SubjectState,
};
pub use ritornel_catalog::credit_store::MatchIds;
use ritornel_domain::artwork::takes_suggestion;
pub use ritornel_domain::artwork::{
    Answer, ArtworkPolicy, ArtworkRole, Asked, At, Key, KeyKind, NextStep, Offered, OwnArt,
    Picture, Rule,
};
use ritornel_domain::identify::Identifier;
use ritornel_source::{
    ExternalId, PictureCredit, PictureKey, PictureKind, PictureOffer, PictureSource,
    ReleaseCredits, SubjectLinks, is_placeholder,
};

use crate::credit_sources::{CASSETTE, Choice, Subject, external, medium};
use crate::identification::together;

/// An album, as far as its covers are looked for by it.
#[derive(Debug, Clone, Default)]
pub struct AlbumCoverInput<'a> {
    /// Its artist, as the library shows it. May be empty.
    pub artist: &'a str,
    /// Its title, as the library shows it. May be empty.
    pub title: &'a str,
    /// Its match in force, or the suggested one where covers are looked for by that.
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
    /// Whether it is only suggested. Then it gives keys to the sources alone that
    /// [take those](takes_suggestion), also where more is stored of the release.
    pub is_suggested: bool,
}

/// A release at another service that a match links to, and that was found to be
/// the same album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedRelease {
    source: String,
    release: Arc<ReleaseCredits>,
}

impl LinkedRelease {
    /// This one, by what is stored `of` it, if the choice, which has to be
    /// [usable](crate::credit_sources::Stored::usable), names it as linked. An
    /// edition that is chosen from a list of the album's is not: nothing says
    /// that it is the release that the album is matched to.
    pub fn of(choice: &Choice, of: Subject, release: Arc<ReleaseCredits>) -> Option<Self> {
        (choice.linked.as_ref() == Some(&of.id)).then_some(Self {
            source: of.source,
            release,
        })
    }
}

/// An artist or somebody credited, as far as pictures of them are looked for.
#[derive(Debug, Clone, Default)]
pub struct ArtistInput<'a> {
    /// Their MusicBrainz ID, or that at Discogs of somebody credited whom only Discogs
    /// knows. Without one nobody is asked.
    pub id: Option<&'a Identifier>,
    /// What MusicBrainz said of them. `None` while that is not known.
    pub links: Option<&'a SubjectLinks>,
}

/// One way to look for a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkKey {
    /// It, as the policy sees it.
    pub key: Key,
    /// What the source is asked by, or found its pictures by.
    pub by: PictureKey,
    /// The pictures that the source told of already, for a key that it is not
    /// asked by. There may be none.
    pub told: Option<Vec<PictureOffer>>,
}

impl ArtworkKey {
    /// The key of a rule. `names` is what is stored of the release that it names.
    fn new(
        rule: Rule<'_>,
        by: PictureKey,
        names: Option<&ReleaseCredits>,
        told: Option<Vec<PictureOffer>>,
    ) -> Self {
        Self {
            key: Key {
                source: rule.source.to_owned(),
                kind: rule.kind,
                cassette_only: names.is_some_and(|of| is_all_cassette(&of.details.media)),
            },
            by,
            told,
        }
    }

    /// What it is stored by.
    pub fn asked_by(&self) -> AskedBy {
        AskedBy {
            source: self.key.source.clone(),
            kind: self.key.kind,
            value: stored_value(&self.by),
        }
    }

    /// One of its pictures again, by what is stored of it, to download. `None` where
    /// its address is not known.
    pub fn picture(&self, role: ArtworkRole, offer: &ArtworkOffer) -> Option<PictureOffer> {
        let credit = offer.credit.clone();
        Some(PictureOffer {
            kind: kind_for(role),
            found_by: self.by.clone(),
            reference: offer.reference.clone(),
            address: offer.address.clone()?,
            size: offer.size,
            credit: credit.map(|(line, link)| PictureCredit { line, link }),
        })
    }

    /// What is known by it as long as nothing is stored of it. A source that told
    /// of no pictures has none as of now, and is not to be asked.
    pub fn first_answer(&self, now_ms: i64) -> Answer {
        match self.told.as_deref() {
            None => Answer::Unasked,
            Some([]) => Answer::NotThere { at_ms: now_ms },
            Some(offers) => {
                let waiting = Offered {
                    picture: Picture::Pending,
                    size: None,
                };
                Answer::There(vec![waiting; offers.len()])
            }
        }
    }
}

/// The text that a key is stored by.
fn stored_value(by: &PictureKey) -> String {
    match by {
        PictureKey::Id(id) => id.value.clone(),
        PictureKey::Barcode { barcode, .. } => barcode.clone(),
        PictureKey::Names { artist, title } => format!("{artist}\n{title}"),
    }
}

/// What a source calls a picture for this role.
pub fn kind_for(role: ArtworkRole) -> PictureKind {
    match role {
        ArtworkRole::Cover => PictureKind::AlbumCover,
        ArtworkRole::Portrait | ArtworkRole::Person => PictureKind::ArtistPortrait,
        ArtworkRole::Header => PictureKind::ArtistHeader,
    }
}

/// What a source has for a role, to store: each picture once, and none that has no
/// name or no address.
pub fn stored_offers(role: ArtworkRole, offers: &[PictureOffer]) -> Vec<ArtworkOffer> {
    let mut stored: Vec<ArtworkOffer> = Vec::new();
    for offer in offers.iter().filter(|of| of.kind == kind_for(role)) {
        let is_usable = !offer.reference.is_empty() && !offer.address.is_empty();
        if !is_usable || stored.iter().any(|of| of.reference == offer.reference) {
            continue;
        }
        let size = offer
            .size
            .filter(|(width, height)| *width > 0 && *height > 0);
        let credit = offer.credit.clone().filter(|of| !of.line.is_empty());
        stored.push(ArtworkOffer {
            reference: offer.reference.clone(),
            address: Some(offer.address.clone()),
            size,
            credit: credit.map(|of| (of.line, of.link.filter(|link| !link.is_empty()))),
        });
    }
    stored
}

/// The keys that an album or an artist has for these sources, in the order of the policy. One
/// that its source would refuse is not among them.
pub fn artwork_keys(
    subject: &dyn LookedFor,
    policy: &ArtworkPolicy,
    sources: &[Arc<dyn PictureSource>],
) -> Vec<ArtworkKey> {
    let keys = policy.rules().filter_map(|rule| {
        let mut sources = sources.iter();
        let source = sources.find(|of| of.description().key == rule.source)?;
        key_at(subject, rule.kind, source.as_ref())
    });
    keys.collect()
}

/// The keys of the rules that nobody is `asked` by, where a picture is stored by
/// them: their source is switched off, takes no such key or refused the
/// listener's credential. What it said before still counts.
pub fn kept_keys(
    subject: &dyn LookedFor,
    policy: &ArtworkPolicy,
    asked: &[ArtworkKey],
    answers: &[StoredAnswer],
) -> Vec<ArtworkKey> {
    let is_asked = |rule: &Rule<'_>| {
        let mut asked = asked.iter().map(|of| &of.key);
        asked.any(|of| of.source == rule.source && of.kind == rule.kind)
    };
    let left = policy.rules().filter(|rule| !is_asked(rule));
    let keys = left.filter_map(|rule| {
        let key = subject.key_of(rule)?;
        let stored = answers.iter().find(|of| of.by == key.asked_by())?;
        let mut pictures = stored.offers.iter().map(|of| of.picture);
        pictures.any(|of| of == Picture::Stored).then_some(key)
    });
    keys.collect()
}

/// What an album or an artist can be looked for by.
pub trait LookedFor {
    /// What a source is asked by, and the release that this names, where it names
    /// one.
    fn by(&self, kind: KeyKind, source: &str) -> Option<(PictureKey, Option<&ReleaseCredits>)>;

    /// Whether it still is what a source was asked by here. A picture that was found
    /// by anything else is another's by now. It says nothing of who may be asked: what
    /// one said that is switched off counts.
    fn still_has(&self, by: &AskedBy) -> bool {
        let key = self.by(by.kind, &by.source);
        key.is_some_and(|(key, _)| stored_value(&key) == by.value)
    }

    /// The key of a rule, whether its source may be asked or not.
    fn key_of(&self, rule: Rule<'_>) -> Option<ArtworkKey> {
        let (by, names) = self.by(rule.kind, rule.source)?;
        Some(ArtworkKey::new(rule, by, names, None))
    }
}

/// The key of this kind for a source, if it takes that.
fn key_at(
    subject: &dyn LookedFor,
    kind: KeyKind,
    source: &dyn PictureSource,
) -> Option<ArtworkKey> {
    let name = source.description().key;
    let (by, names) = subject.by(kind, name)?;
    // Its pictures came with its credits.
    let told = names.filter(|_| kind == KeyKind::LinkedRelease);
    let told = told.map(|release| source.offers_in(release));
    let is_usable = told.is_some() || source.takes(&by);
    let rule = Rule { source: name, kind };
    is_usable.then(|| ArtworkKey::new(rule, by, names, told))
}

impl LookedFor for ArtistInput<'_> {
    fn by(&self, kind: KeyKind, _source: &str) -> Option<(PictureKey, Option<&ReleaseCredits>)> {
        let id = external(self.id?);
        if id.scheme == DISCOGS_ARTIST {
            return (kind == KeyKind::LinkedArtist).then_some((PictureKey::Id(id), None));
        }
        let mbid = id.mbid_of(ARTIST)?;
        if is_placeholder(&mbid) {
            return None;
        }
        let (scheme, value) = match kind {
            KeyKind::Artist => (ARTIST, mbid),
            KeyKind::Wikidata => ("wikidata", self.links?.wikidata.clone()?),
            KeyKind::LinkedArtist => (DISCOGS_ARTIST, self.links?.discogs.clone()?),
            KeyKind::Release
            | KeyKind::ReleaseGroup
            | KeyKind::Barcode
            | KeyKind::Names
            | KeyKind::LinkedRelease => return None,
        };
        Some((PictureKey::Id(ExternalId::new(scheme, value)), None))
    }

    /// While it is not known what they link to, what was found by a link stays.
    fn still_has(&self, by: &AskedBy) -> bool {
        match self.by(by.kind, &by.source) {
            Some((key, _)) => stored_value(&key) == by.value,
            None => self.id.is_some() && self.links.is_none() && by.kind != KeyKind::Artist,
        }
    }
}

impl LookedFor for AlbumCoverInput<'_> {
    fn by(&self, kind: KeyKind, source: &str) -> Option<(PictureKey, Option<&ReleaseCredits>)> {
        let gives = |of: &&MatchedAlbum<'_>| !of.is_suggested || takes_suggestion(source, kind);
        let matched = self.matched.as_ref().filter(gives);
        Some(match kind {
            KeyKind::Release => {
                let id = matched?.edition?;
                (PictureKey::Id(external(id)), matched?.release)
            }
            // Its covers may be of any edition.
            KeyKind::ReleaseGroup => {
                let matched = matched?;
                let stored = || matched.release?.album.clone();
                let id = matched.album.map(external).or_else(stored)?;
                (PictureKey::Id(id), None)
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
                (by, Some(release))
            }
            KeyKind::Names => {
                let (artist, title) = (stated(self.artist)?, stated(self.title)?);
                (PictureKey::Names { artist, title }, None)
            }
            KeyKind::LinkedRelease => {
                let mut linked = matched?.linked.iter();
                let release = &*linked.find(|of| of.source == source)?.release;
                (PictureKey::Id(release.edition.clone()), Some(release))
            }
            KeyKind::Artist | KeyKind::Wikidata | KeyKind::LinkedArtist => return None,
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

    use ritornel_source::{
        BoxFuture, Contributor, Description, Details, Download, Error, Pressing, Priority,
        SubjectKind,
    };

    use super::*;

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
            _expected: SubjectKind,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<ritornel_source::PictureOffers, Error>> {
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
            disambiguation: None,
            disc_tracks: Vec::new(),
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
        LinkedRelease::of(&choice(Some(&of)), subject(&of), Arc::new(release))
    }

    fn choice(linked: Option<&Identifier>) -> Choice {
        Choice {
            documents: vec![id("discogs:release", "1"), id("discogs:release", "2")],
            linked: linked.cloned(),
            basis: String::new(),
        }
    }

    fn subject(of: &Identifier) -> Subject {
        Subject {
            source: "discogs".to_owned(),
            id: of.clone(),
        }
    }

    /// The keys of an album with a full match, changed by `change`.
    fn keys_of(
        formats: &[Option<String>],
        linked: &[LinkedRelease],
        change: impl FnOnce(&mut AlbumCoverInput<'_>),
    ) -> Vec<ArtworkKey> {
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
                is_suggested: false,
            }),
        };
        change(&mut input);
        artwork_keys(
            &input,
            &ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap(),
            &sources(),
        )
    }

    fn names(keys: &[ArtworkKey]) -> Vec<&'static str> {
        keys.iter().map(|of| of.key.kind.name()).collect()
    }

    fn cassettes(keys: &[ArtworkKey]) -> Vec<&'static str> {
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

    /// Also where the release and what it links to are stored.
    #[test]
    fn suggested_match_gives_the_keys_of_the_archive() {
        let linked = [linked(&cd(), 1).unwrap()];
        let suggest = |album: &mut AlbumCoverInput<'_>| {
            album.matched.as_mut().unwrap().is_suggested = true;
        };
        let keys = keys_of(&cd(), &linked, suggest);
        assert_eq!(names(&keys), ["release", "release_group", "names"]);
        assert_eq!(keys[0].key.source, "coverartarchive");
        assert_eq!(keys[1].key.source, "coverartarchive");
        // What an attached match found by the others is not the album's any more.
        let before = keys_of(&cd(), &linked, |_| ());
        keys_of(&cd(), &linked, |album| {
            suggest(album);
            let still = before.iter().filter(|key| album.still_has(&key.asked_by()));
            let still: Vec<_> = still.map(|key| key.key.kind.name()).collect();
            assert_eq!(still, ["release", "release_group", "names"]);
        });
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
            let keys = artwork_keys(
                &input,
                &ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap(),
                &sources(),
            );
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
            let keys = artwork_keys(
                &input,
                &ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap(),
                &sources(),
            );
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
        let policy = ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap();
        let of = |sources: &[_]| names(&artwork_keys(&input, &policy, sources));
        assert_eq!(of(&sources()), ["names", "linked_release"]);
        // One that the settings turn off is not given.
        assert_eq!(of(&sources()[1..]), ["names"]);
        assert_eq!(of(&sources()[..1]), ["linked_release"]);
        assert_eq!(of(&[source("itunes", |_| false)]), [""; 0]);
    }

    #[test]
    fn linked_release_is_the_one_that_the_choice_says() {
        let of = id("discogs:release", "1");
        let release = Arc::new(release("discogs:release", Details::default()));
        let linked = |to| LinkedRelease::of(&choice(to), subject(&of), Arc::clone(&release));
        assert!(linked(Some(&of)).is_some());
        // The album is linked to a master alone: its editions come from a list.
        assert_eq!(linked(None), None);
        assert_eq!(linked(Some(&id("discogs:release", "2"))), None);
    }

    /// Of what is not the album's any more, no cover is shown.
    #[test]
    fn album_still_has_what_it_is_asked_by_now() {
        let linked = [linked(&cd(), 1).unwrap()];
        let asked: Vec<_> = keys_of(&cd(), &linked, |_| ())
            .iter()
            .map(ArtworkKey::asked_by)
            .collect();
        let held = |change: fn(&mut AlbumCoverInput<'_>)| {
            let mut held = Vec::new();
            keys_of(&cd(), &linked, |album| {
                change(album);
                let still = asked.iter().filter(|by| album.still_has(by));
                held.extend(still.map(|by| by.kind.name()));
            });
            held
        };
        let all = [
            "release",
            "release_group",
            "barcode",
            "names",
            "linked_release",
        ];
        assert_eq!(held(|_| ()), all);
        assert_eq!(held(|of| of.matched = None), ["names"]);
        assert_eq!(held(|of| of.title = "Copper Hours").len(), 4);
        let without_link = held(|of| of.matched.as_mut().unwrap().linked = &[]);
        assert_eq!(without_link, all[..4]);
    }

    #[test]
    fn offers_are_stored_once_and_with_a_name() {
        let offer = |reference: &str, address: &str| PictureOffer {
            kind: PictureKind::AlbumCover,
            found_by: PictureKey::Id(ExternalId::new("discogs:release", "1")),
            reference: reference.to_owned(),
            address: address.to_owned(),
            size: Some((600, 0)),
            credit: None,
        };
        let offers = [
            offer("a", "x"),
            offer("a", "y"),
            offer("", "z"),
            offer("b", ""),
        ];
        let [stored] = &stored_offers(ArtworkRole::Cover, &offers)[..] else {
            panic!("not one");
        };
        assert_eq!((stored.address.as_deref(), stored.size), (Some("x"), None));
    }

    #[test]
    fn credit_is_kept_without_a_link() {
        let credit = |line: &str, link: Option<&str>| PictureCredit {
            line: line.to_owned(),
            link: link.map(str::to_owned),
        };
        let key = keys_of(&cd(), &[], |_| ()).remove(0);
        for (given, kept) in [
            (credit("Moss", None), Some(credit("Moss", None))),
            (credit("Moss", Some("")), Some(credit("Moss", None))),
            (
                credit("Wren", Some("https://w.example")),
                Some(credit("Wren", Some("https://w.example"))),
            ),
            (credit("", Some("https://w.example")), None),
        ] {
            let offer = PictureOffer {
                kind: PictureKind::AlbumCover,
                found_by: key.by.clone(),
                reference: "a".to_owned(),
                address: "x".to_owned(),
                size: None,
                credit: Some(given),
            };
            let stored = stored_offers(ArtworkRole::Cover, &[offer]).remove(0);
            let again = key.picture(ArtworkRole::Cover, &stored).unwrap();
            assert_eq!(again.credit, kept);
        }
    }

    #[test]
    fn linked_release_is_never_asked_about() {
        let policy = ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap();
        for (pictures, answer, step) in [
            (0, Answer::NotThere { at_ms: NOW }, NextStep::Done(None)),
            (
                2,
                Answer::There(vec![
                    Offered {
                        picture: Picture::Pending,
                        size: None,
                    };
                    2
                ]),
                NextStep::Download(At { key: 0, offer: 0 }),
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
            assert_eq!(policy.next_step(&[asked], OwnArt::None, NOW), step);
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

    /// Each service is asked by an ID, and nobody by a name.
    #[test]
    fn artist_is_looked_for_by_ids() {
        let mbid = id(ARTIST, "0000000A-0000-4000-8000-000000000000");
        let links = SubjectLinks {
            kind: SubjectKind::Person,
            wikidata: Some("Q42".to_owned()),
            discogs: Some("72".to_owned()),
            members: Vec::new(),
        };
        let policy = ArtworkPolicy::shipped(ArtworkRole::Portrait).unwrap();
        let by = |artist: &ArtistInput<'_>| -> Vec<String> {
            let keys = policy.rules().filter_map(|rule| artist.key_of(rule));
            keys.map(|key| key.asked_by().value).collect()
        };
        let lower = "0000000a-0000-4000-8000-000000000000";
        let mut artist = ArtistInput {
            id: Some(&mbid),
            links: Some(&links),
        };
        assert_eq!(by(&artist), [lower, lower, "Q42", "72"]);
        let commons = AskedBy {
            source: "wikimedia".to_owned(),
            kind: KeyKind::Wikidata,
            value: "Q41".to_owned(),
        };
        // They link to another item by now.
        assert!(!artist.still_has(&commons));
        artist.links = None;
        assert_eq!(by(&artist), [lower, lower]);
        assert!(artist.still_has(&commons));
        assert_eq!(by(&ArtistInput::default()), [""; 0]);
        for nobody in ["89ad4ac3-39f7-470e-963a-56509c546377", "no ID"] {
            let nobody = ArtistInput {
                id: Some(&id(ARTIST, nobody)),
                links: Some(&links),
            };
            assert_eq!(by(&nobody), [""; 0]);
        }
        let at_discogs = id(DISCOGS_ARTIST, "72");
        let mut credited = ArtistInput {
            id: Some(&at_discogs),
            links: None,
        };
        assert_eq!(by(&credited), ["72"]);
        // It is their own ID, whatever anybody links to.
        credited.links = Some(&links);
        assert_eq!(by(&credited), ["72"]);
    }
}
