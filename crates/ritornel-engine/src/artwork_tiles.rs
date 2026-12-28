//! The pictures that a listener chooses from, one tile for each picture. See "The
//! chooser" in docs/internals/artwork.md.

use std::collections::HashMap;

use ritornel_contract::hex;

use crate::artwork::{
    Answer, ArtworkChoices, ArtworkKey, ArtworkOffer, ArtworkPolicy, Asked, AskedBy, At, LookedFor,
    OfferId, Offered as OfferedPicture, OwnArt, PickedPicture, Picture, Shows, StoredOffer,
    StoredPicture,
};

/// The ID of the tile that is the subject's own picture.
const OWN: &str = "own";

/// The ID of the tile of a picked picture that no source offers any more.
const PICKED: &str = "picked";

/// One picture that an album or an artist can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    /// Names it in a choice. The same picture keeps it for as long as the same offer
    /// stands for it.
    pub id: String,
    /// The picture, unless it is still to be downloaded.
    pub picture: Option<StoredPicture>,
    /// What picking it keeps, or `None` for the subject's own picture.
    pub pick: Option<PickedPicture>,
    /// Who has it, each source once.
    pub sources: Vec<TileSource>,
    /// Whether it was found by a release that is all cassettes.
    pub cassette_only: bool,
    /// Whether it is what shows without a choice. A small cover of the files never is, though
    /// it shows until a better one is found: picking it is a choice.
    pub is_automatic: bool,
    /// Whether the listener picked it.
    pub is_chosen: bool,
}

/// A source that has the picture of a tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileSource {
    /// Its key.
    pub key: String,
    /// Whether everything that found it there may be of another edition.
    pub edition_unsure: bool,
    /// The line to show with it.
    pub credit: Option<String>,
    /// The page that this line links to.
    pub credit_url: Option<String>,
}

/// The tiles of an album or an artist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiles {
    /// They, in order: its own picture, then what was found in the order of the
    /// policy, then a picked one that is not among it.
    pub tiles: Vec<Tile>,
    /// The offer that shows without a choice, where it has no picture of its own or only a
    /// small one.
    pub automatic: Option<OfferId>,
    /// Stands for all that the listener is shown, and for what the choices rest on.
    pub seen: String,
}

/// An offer, with its key.
struct Offered<'a> {
    key: &'a ArtworkKey,
    by: AskedBy,
    offer: &'a ArtworkOffer,
    picture: Option<&'a StoredPicture>,
    edition_unsure: bool,
}

impl Offered<'_> {
    fn id(&self) -> String {
        let AskedBy {
            source,
            kind,
            value,
        } = &self.by;
        let mut hash = blake3::Hasher::new();
        for part in [source, kind.name(), value, &self.offer.reference] {
            hash.update(part.as_bytes());
            hash.update(&[0]);
        }
        hex::encode(hash.finalize().as_bytes().get(..16).unwrap_or_default())
    }

    fn source(&self) -> TileSource {
        let credit = self.offer.credit.clone().unzip();
        TileSource {
            key: self.by.source.clone(),
            edition_unsure: self.edition_unsure,
            credit: credit.0,
            credit_url: credit.1.flatten(),
        }
    }

    fn pick(&self) -> PickedPicture {
        let source = self.source();
        PickedPicture {
            source: source.key,
            asset: self.offer.reference.clone(),
            address: self.offer.address.clone(),
            credit: source.credit,
            link: source.credit_url,
            hash: self.picture.map(|of| hex::encode(&of.hash)),
            width: self.picture.and_then(|of| of.width),
            height: self.picture.and_then(|of| of.height),
            found_by: Some(self.by.kind.name().to_owned()),
            edition_unsure: source.edition_unsure,
        }
    }
}

/// The tiles of an album or an artist, from what is stored of it. `pixels` has the hash of the
/// pixels of each downloaded picture, by that of its bytes: pictures that are the same
/// are one tile, which the first of them in the order stands for. What was found by
/// anything that it is no more is left out, as are offers without a picture.
pub fn tiles(
    subject: &dyn LookedFor,
    policy: &ArtworkPolicy,
    choices: &ArtworkChoices,
    pixels: &HashMap<[u8; 32], [u8; 32]>,
) -> Tiles {
    let keys: Vec<ArtworkKey> = policy.rules().filter_map(|of| subject.key_of(of)).collect();
    let stored = |by: &AskedBy| {
        let mut answers = choices.record.answers.iter();
        answers.find(|answer| answer.by == *by)
    };
    let asked = keys.iter().map(|key| {
        let answer = stored(&key.asked_by());
        let offers = answer.map(|answer| &answer.offers);
        let offers = offers.into_iter().flatten().map(|of| OfferedPicture {
            picture: of.picture,
            size: of.offer.size,
        });
        Asked {
            key: key.key.clone(),
            answer: Answer::There(offers.collect()),
        }
    });
    let asked: Vec<Asked> = asked.collect();
    let offered = |At { key, offer }: At| {
        let key = keys.get(key)?;
        let by = key.asked_by();
        let StoredOffer { offer, picture, .. } = stored(&by)?.offers.get(offer)?;
        let of = (by, offer.reference.clone());
        let stored = choices.pictures.get(&of);
        (*picture != Picture::Dropped).then_some(Offered {
            key,
            edition_unsure: choices.record.of.is_edition_unsure(of.0.kind),
            by: of.0,
            offer,
            picture: stored,
        })
    };
    let automatic = policy.automatic(&asked, choices.record.of.own_art);

    let mut tiles: Vec<(Option<[u8; 32]>, Tile)> = Vec::new();
    tiles.extend(choices.own.clone().map(|own| {
        let own = Tile {
            id: OWN.to_owned(),
            picture: Some(own),
            pick: None,
            sources: Vec::new(),
            cassette_only: false,
            is_automatic: choices.record.of.own_art == OwnArt::Usable,
            is_chosen: choices
                .chosen
                .as_ref()
                .is_some_and(|of| of.shows == Shows::Own),
        };
        (None, own)
    }));
    let picked = choices.chosen.as_ref().and_then(|of| of.picked());
    let shown = choices.chosen.as_ref().and_then(|of| of.shown.as_ref());
    let mut has_chosen = false;
    for at in policy.in_order(&asked) {
        let Some(mut of) = offered(at) else { continue };
        // One tile stands for it, also while two offers of it are to be downloaded.
        let is_chosen = !has_chosen
            && picked.is_some_and(|picked| {
                (&picked.source, &picked.asset) == (&of.by.source, &of.offer.reference)
            });
        has_chosen |= is_chosen;
        if is_chosen {
            // It may show from a file while its offer is to be downloaded again.
            of.picture = of.picture.or(shown);
        }
        let is_automatic = automatic == Some(at);
        let hash = of.picture.map(|of| of.hash);
        let seen_as = hash.map(|hash| *pixels.get(&hash).unwrap_or(&hash));
        let same = tiles
            .iter_mut()
            .find(|(has, _)| has.is_some() && *has == seen_as);
        if let Some((_, tile)) = same {
            tile.is_automatic |= is_automatic;
            tile.is_chosen |= is_chosen;
            let source = of.source();
            match tile.sources.iter_mut().find(|has| has.key == source.key) {
                Some(has) => has.edition_unsure &= source.edition_unsure,
                None => tile.sources.push(source),
            }
            continue;
        }
        let tile = Tile {
            id: of.id(),
            picture: of.picture.cloned(),
            pick: Some(of.pick()),
            sources: vec![of.source()],
            cassette_only: of.key.key.cassette_only,
            is_automatic,
            is_chosen,
        };
        tiles.push((seen_as, tile));
    }
    let mut tiles: Vec<Tile> = tiles.into_iter().map(|(_, tile)| tile).collect();
    if let Some(picked) = picked
        && !has_chosen
    {
        tiles.push(Tile {
            id: PICKED.to_owned(),
            picture: shown.cloned(),
            pick: Some(picked.clone()),
            sources: vec![TileSource {
                key: picked.source.clone(),
                edition_unsure: picked.edition_unsure,
                credit: picked.credit.clone(),
                credit_url: picked.link.clone(),
            }],
            cassette_only: false,
            is_automatic: false,
            is_chosen: true,
        });
    }
    let mut seen = blake3::Hasher::new();
    seen.update(choices.seen.as_bytes());
    for tile in &tiles {
        seen.update(tile.id.as_bytes());
        seen.update(&[0]);
        for source in &tile.sources {
            seen.update(source.key.as_bytes());
            seen.update(&[0]);
        }
    }
    let automatic = automatic.and_then(offered).map(|of| OfferId {
        of: choices.record.of.of,
        by: of.by,
        reference: of.offer.reference.clone(),
    });
    Tiles {
        tiles,
        automatic,
        seen: seen.finalize().to_hex().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use ritornel_domain::identify::Identifier;
    use ritornel_source::{Details, ExternalId, Pressing, ReleaseCredits};

    use super::*;
    use crate::Id;
    use crate::artwork::{
        AlbumCoverInput, ArtworkOf, ArtworkRecord, ArtworkRole, ChosenPicture, KeyKind, KnownBy,
        MatchedAlbum, StoredAnswer, SubjectState,
    };

    /// What names an offer: who has it, by which key, and its own name for it.
    type Of = (KeyKind, &'static str);

    fn by(kind: KeyKind) -> AskedBy {
        let (source, value) = match kind {
            KeyKind::Release => ("coverartarchive", "1"),
            KeyKind::ReleaseGroup => ("coverartarchive", "2"),
            _ => ("itunes", "Moss Arcade\nTin Weather"),
        };
        AskedBy {
            source: source.to_owned(),
            kind,
            value: value.to_owned(),
        }
    }

    fn picture(byte: u8) -> StoredPicture {
        StoredPicture {
            art: Id::from_bytes([byte; 16]),
            hash: [byte; 32],
            width: Some(600),
            height: Some(600),
        }
    }

    /// The tiles of a matched album, on this medium, with these offers: each with the
    /// bytes and the pixels of its picture, or to be downloaded.
    fn of(medium: &str, offers: &[(Of, Option<(u8, u8)>)], picked: Option<Of>) -> Vec<Tile> {
        showing(medium, offers, picked, None)
    }

    /// The same while the picked picture shows, which has these bytes.
    fn showing(
        medium: &str,
        offers: &[(Of, Option<(u8, u8)>)],
        picked: Option<Of>,
        shown: Option<u8>,
    ) -> Vec<Tile> {
        let id = |scheme: &str, value: &str| Identifier {
            scheme: scheme.to_owned(),
            value: value.to_owned(),
        };
        let edition = id("musicbrainz:release", "1");
        let group = id("musicbrainz:release-group", "2");
        let release = ReleaseCredits {
            edition: ExternalId::new("musicbrainz:release", "1"),
            album: None,
            title: "Tin Weather".to_owned(),
            album_title: None,
            version_notes: Vec::new(),
            disambiguation: None,
            disc_tracks: Vec::new(),
            artists: Vec::new(),
            album_artists: Vec::new(),
            pressing: Pressing::default(),
            tracks: Vec::new(),
            credits: Vec::new(),
            links: Vec::new(),
            details: Details {
                media: vec![Some(medium.to_owned())],
                ..Details::default()
            },
        };
        let album = AlbumCoverInput {
            artist: "Moss Arcade",
            title: "Tin Weather",
            matched: Some(MatchedAlbum {
                edition: Some(&edition),
                album: Some(&group),
                release: Some(&release),
                linked: &[],
                is_suggested: false,
            }),
        };
        let mut answers: Vec<StoredAnswer> = Vec::new();
        let (mut pictures, mut pixels) = (HashMap::new(), HashMap::new());
        for ((kind, reference), stored) in offers {
            let offer = ArtworkOffer {
                reference: (*reference).to_owned(),
                address: Some(format!("https://pictures.invalid/{reference}")),
                size: None,
                credit: None,
            };
            let offer = StoredOffer {
                offer,
                picture: stored.map_or(Picture::Pending, |_| Picture::Stored),
                image: stored.map(|(bytes, _)| picture(bytes).art),
            };
            if let Some((bytes, seen_as)) = *stored {
                pictures.insert((by(*kind), (*reference).to_owned()), picture(bytes));
                pixels.insert([bytes; 32], [seen_as; 32]);
            }
            match answers.iter_mut().find(|answer| answer.by == by(*kind)) {
                Some(answer) => answer.offers.push(offer),
                None => answers.push(StoredAnswer {
                    by: by(*kind),
                    asked_at_ms: 0,
                    offers: vec![offer],
                }),
            }
        }
        let picked = picked.map(|(kind, reference)| PickedPicture {
            source: by(kind).source,
            asset: reference.to_owned(),
            address: Some(format!("https://pictures.invalid/{reference}")),
            credit: None,
            link: None,
            hash: None,
            width: None,
            height: None,
            found_by: None,
            edition_unsure: false,
        });
        let choices = ArtworkChoices {
            record: ArtworkRecord {
                of: SubjectState {
                    of: ArtworkOf::Cover(Id::from_bytes([1; 16])),
                    known_by: KnownBy::Artist(None),
                    own_art: OwnArt::None,
                },
                ids: Default::default(),
                links: None,
                answers,
                shown: None,
                is_chosen: picked.is_some(),
            },
            pictures,
            own: None,
            chosen: picked.map(|picked| ChosenPicture {
                id: Id::from_bytes([2; 16]),
                shows: Shows::Picture(picked),
                shown: shown.map(picture),
            }),
            library_revision: 1,
            seen: String::new(),
        };
        tiles(
            &album,
            &ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap(),
            &choices,
            &pixels,
        )
        .tiles
    }

    fn sources(tile: &Tile) -> Vec<(&str, bool)> {
        let sources = tile.sources.iter();
        sources.map(|of| (&*of.key, of.edition_unsure)).collect()
    }

    fn assets(tiles: &[Tile]) -> Vec<&str> {
        let picks = tiles.iter().filter_map(|tile| tile.pick.as_ref());
        picks.map(|pick| &*pick.asset).collect()
    }

    fn chosen(tiles: &[Tile]) -> Vec<bool> {
        tiles.iter().map(|tile| tile.is_chosen).collect()
    }

    /// The release is a cassette, and its cover is the one that iTunes has in another
    /// file. That one comes first, and is no cassette's.
    #[test]
    fn same_pixels_of_a_cassette_join_what_comes_first() {
        let offers = [
            ((KeyKind::Release, "tape"), Some((1, 9))),
            ((KeyKind::Release, "back"), Some((2, 8))),
            ((KeyKind::Names, "disc"), Some((3, 9))),
        ];
        let tiles = of("Cassette", &offers, None);
        assert_eq!(assets(&tiles), ["disc", "back"]);
        let expected = [("itunes", true), ("coverartarchive", false)];
        assert_eq!(sources(&tiles[0]), expected);
        let is = |tile: &Tile| (tile.cassette_only, tile.is_automatic);
        assert_eq!(
            (is(&tiles[0]), is(&tiles[1])),
            ((false, true), (true, false))
        );
    }

    /// The archive has it for the very release as well as for the album.
    #[test]
    fn source_is_named_once_with_its_surest_word() {
        let group = ((KeyKind::ReleaseGroup, "front"), Some((1, 9)));
        let release = ((KeyKind::Release, "front"), Some((1, 9)));
        for (offers, is_unsure) in [(&[group, release][..], false), (&[group][..], true)] {
            let tiles = of("CD", offers, None);
            assert_eq!(tiles.len(), 1);
            assert_eq!(sources(&tiles[0]), [("coverartarchive", is_unsure)]);
        }
    }

    /// Nobody knows yet that they are the same.
    #[test]
    fn one_tile_is_chosen_of_two_that_wait_for_the_same_picture() {
        let offers = [
            ((KeyKind::Release, "front"), None),
            ((KeyKind::ReleaseGroup, "front"), None),
        ];
        let tiles = of("CD", &offers, Some((KeyKind::Release, "front")));
        assert_eq!(chosen(&tiles), [true, false]);
    }

    /// The cache has lost it, and a file of another album is the same picture.
    #[test]
    fn chosen_tile_has_the_picture_that_shows_while_its_offer_waits() {
        let offers = [
            ((KeyKind::Release, "front"), None),
            ((KeyKind::Release, "back"), None),
        ];
        let tiles = showing("CD", &offers, Some((KeyKind::Release, "back")), Some(7));
        assert_eq!(assets(&tiles), ["front", "back"]);
        assert_eq!(chosen(&tiles), [false, true]);
        let pictures: Vec<_> = tiles.into_iter().map(|tile| tile.picture).collect();
        assert_eq!(pictures, [None, Some(picture(7))]);
    }

    /// Another source stands for the tile, and what was picked is no tile of its own.
    #[test]
    fn tile_is_chosen_by_an_offer_that_does_not_stand_for_it() {
        let offers = [
            ((KeyKind::Release, "front"), Some((1, 9))),
            ((KeyKind::Release, "back"), Some((2, 8))),
            ((KeyKind::Names, "same"), Some((3, 9))),
        ];
        let tiles = of("CD", &offers, Some((KeyKind::Names, "same")));
        assert_eq!(assets(&tiles), ["front", "back"]);
        assert_eq!(chosen(&tiles), [true, false]);
    }
}
