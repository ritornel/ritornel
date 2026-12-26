use super::*;
use crate::artwork::tests::{offers, tile};

#[test]
fn card_and_wells_fit_each_window() {
    let cover = ArtworkSubject::AlbumCover {
        album: AlbumRef::Release {
            id: super::super::tests::release(),
        },
    };
    for (width, limit) in [
        (600., 1),
        (900., 2),
        (1100., 3),
        (1400., 3),
        (2000., 3),
        (2600., 3),
    ] {
        for count in [1, 2, 3, 5, 6] {
            let grid = Grid::new(width, count, cover);
            assert_eq!(grid.columns, limit.min(count));
            let expected = match grid.columns {
                1 => (400., 352.),
                2 => (744., 336.),
                _ => (936., 280.),
            };
            assert_eq!((grid.width, grid.well.width), expected);
        }
    }
    assert_eq!(Grid::new(639., 3, cover).columns, 1);
    assert_eq!(Grid::new(640., 3, cover).width, 608.);
    assert_eq!(Grid::new(640., 3, cover).well.width, 268.);
    assert_eq!(Grid::new(967., 3, cover).columns, 2);
    assert_eq!(Grid::new(968., 3, cover).columns, 3);
}

#[test]
fn captions_use_the_surest_edition_on_a_merged_tile() {
    let mut scan = tile("a", "Cover Art Archive");
    assert_eq!(sources(&scan, COVER), "Cover Art Archive");
    assert_eq!(details(&scan), "");
    scan.sources.extend(tile("b", "Discogs").sources);
    assert_eq!(sources(&scan, COVER), "Cover Art Archive · Discogs");
    scan.width = Some(1200);
    scan.height = Some(1180);
    scan.cassette_only = true;
    for source in &mut scan.sources {
        source.edition_unsure = true;
    }
    assert_eq!(
        details(&scan),
        "1,200 × 1,180 · Cassette · Possibly another edition"
    );
    scan.sources.extend(tile("c", "iTunes").sources);
    assert_eq!(details(&scan), "1,200 × 1,180 · Cassette");
    scan.kind = ArtworkTileKind::Own;
    scan.sources.clear();
    assert_eq!(sources(&scan, COVER), "Files");
    assert_eq!(sources(&scan, PORTRAIT), "Picture folder");
    assert_eq!(details(&scan), "1,200 × 1,180 · Cassette");
}

#[test]
fn looking_and_missing_pick_states() {
    use ArtworkKeyState::*;
    let mut found = offers("first", &["a"]);
    assert_eq!(progress(&found, false), "");
    assert_eq!(progress(&found, true), "Looking…");
    for (state, words) in [
        (Asking, "Fetching selection…"),
        (NotNow, "Selection unavailable"),
        (Off, "Lookups off"),
        (NoToken, "Token missing"),
        (TokenRefused, "Token refused"),
        (NotThere, "Selection no longer at source"),
    ] {
        found.pick_state = Some(state);
        assert_eq!(progress(&found, false), words);
    }
}

#[test]
fn artist_wells_keep_the_hub_crop() {
    let artist_id = ritornel_contract::Id::from_bytes([3; 16]).into();
    let portrait = ArtworkSubject::ArtistPortrait { artist_id };
    let header = ArtworkSubject::ArtistHeader { artist_id };
    for width in [600., 967., 968., 1100., 1400., 2000., 2600.] {
        for count in [0, 1, 2, 3, 5, 6] {
            let square = Grid::new(width, count, portrait);
            let band = Grid::new(width, count, header);
            assert_eq!(square.well.width, square.well.height);
            assert_eq!(band.well.width, 3. * band.well.height);
            assert_eq!(band.columns, if count < 2 || width < 968. { 1 } else { 2 });
            for grid in [square, band] {
                assert!(grid.width <= width - 2. * space::XL);
                let n = grid.columns as f32;
                assert_eq!(grid.width, n * grid.well.width + (n + 1.) * 24.);
            }
        }
    }
}
