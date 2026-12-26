//! The covers that a listener chooses from, one tile for each picture. See "The
//! chooser" in docs/internals/artwork.md.

use std::collections::HashMap;

use ritornel_contract::hex;

use crate::artwork::{
    AlbumCoverInput, Answer, Asked, AskedBy, At, CoverChoices, CoverKey, CoverOffer, CoverPolicy,
    OfferId, PickedCover, Picture, StoredPicture,
};

/// The ID of the tile that is the files' own art.
const OWN: &str = "own";

/// The ID of the tile of a picked cover that no source offers any more.
const PICKED: &str = "picked";

/// One picture that an album can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    /// Names it in a choice. The same picture keeps it for as long as the same offer
    /// stands for it.
    pub id: String,
    /// The picture, unless it is still to be downloaded.
    pub picture: Option<StoredPicture>,
    /// What picking it keeps, or `None` for the files' own art.
    pub pick: Option<PickedCover>,
    /// Who has it, each source once.
    pub sources: Vec<TileSource>,
    /// Whether it was found by a release that is all cassettes.
    pub cassette_only: bool,
    /// Whether it is what shows without a choice.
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

/// The tiles of an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiles {
    /// They, in order: the files' own art, then what was found in the order of the
    /// policy, then a picked cover that is not among it.
    pub tiles: Vec<Tile>,
    /// The offer that shows without a choice, where the files have no art.
    pub automatic: Option<OfferId>,
    /// Stands for all that the listener is shown, and for what the choices rest on.
    pub seen: String,
}

/// An offer, with its key.
struct Offered<'a> {
    key: &'a CoverKey,
    by: AskedBy,
    offer: &'a CoverOffer,
    picture: Option<&'a StoredPicture>,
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
            edition_unsure: self.by.kind.is_edition_unsure(),
            credit: credit.0,
            credit_url: credit.1,
        }
    }

    fn pick(&self) -> PickedCover {
        let source = self.source();
        PickedCover {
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

/// The tiles of an album, from what is stored of it. `pixels` has the hash of the
/// pixels of each downloaded picture, by that of its bytes: pictures that are the same
/// are one tile, which the first of them in the order stands for. What was found by
/// anything that the album is no more is left out, as are offers without a picture.
pub fn tiles(
    album: &AlbumCoverInput<'_>,
    policy: &CoverPolicy,
    choices: &CoverChoices,
    pixels: &HashMap<[u8; 32], [u8; 32]>,
) -> Tiles {
    let release = choices.record.of.release;
    let keys: Vec<CoverKey> = policy.rules().filter_map(|of| album.key_of(of)).collect();
    let stored = |by: &AskedBy| {
        let mut answers = choices.record.answers.iter();
        answers.find(|answer| answer.by == *by)
    };
    let asked = keys.iter().map(|key| {
        let offers = stored(&key.asked_by()).map(|answer| &answer.offers);
        let pictures = offers.into_iter().flatten().map(|(_, picture)| *picture);
        Asked {
            key: key.key.clone(),
            answer: Answer::There(pictures.collect()),
        }
    });
    let asked: Vec<Asked> = asked.collect();
    let offered = |At { key, offer }: At| {
        let key = keys.get(key)?;
        let by = key.asked_by();
        let (offer, picture) = stored(&by)?.offers.get(offer)?;
        let of = (by, offer.reference.clone());
        let stored = choices.pictures.get(&of);
        (*picture != Picture::Dropped).then_some(Offered {
            key,
            by: of.0,
            offer,
            picture: stored,
        })
    };
    let automatic = choices.own.is_none().then(|| policy.automatic(&asked));
    let automatic = automatic.flatten();

    let mut tiles: Vec<(Option<[u8; 32]>, Tile)> = Vec::new();
    tiles.extend(choices.own.clone().map(|own| {
        let own = Tile {
            id: OWN.to_owned(),
            picture: Some(own),
            pick: None,
            sources: Vec::new(),
            cassette_only: false,
            is_automatic: true,
            is_chosen: false,
        };
        (None, own)
    }));
    let picked = choices.chosen.as_ref().and_then(|of| of.picked.as_ref());
    for at in policy.in_order(&asked) {
        let Some(of) = offered(at) else { continue };
        let is_chosen = picked.is_some_and(|picked| {
            (&picked.source, &picked.asset) == (&of.by.source, &of.offer.reference)
        });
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
        && !tiles.iter().any(|tile| tile.is_chosen)
    {
        let shown = choices.chosen.as_ref().and_then(|of| of.shown.clone());
        tiles.push(Tile {
            id: PICKED.to_owned(),
            picture: shown,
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
        release,
        by: of.by,
        reference: of.offer.reference.clone(),
    });
    Tiles {
        tiles,
        automatic,
        seen: seen.finalize().to_hex().to_string(),
    }
}
