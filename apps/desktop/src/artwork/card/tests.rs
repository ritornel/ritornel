use super::*;
use crate::artwork::tests::{offers, tile};

#[test]
fn card_and_wells_fit_each_window() {
    for (width, limit) in [
        (600., 1),
        (900., 2),
        (1100., 3),
        (1400., 3),
        (2000., 3),
        (2600., 3),
    ] {
        for count in [1, 2, 3, 5, 6] {
            let grid = Grid::new(width, count);
            assert_eq!(grid.columns, limit.min(count));
            let expected = match grid.columns {
                1 => (400., 352.),
                2 => (744., 336.),
                _ => (936., 280.),
            };
            assert_eq!((grid.width, grid.side), expected);
        }
    }
    assert_eq!(Grid::new(639., 3).columns, 1);
    assert_eq!(Grid::new(640., 3).width, 608.);
    assert_eq!(Grid::new(640., 3).side, 268.);
    assert_eq!(Grid::new(967., 3).columns, 2);
    assert_eq!(Grid::new(968., 3).columns, 3);
}

#[test]
fn captions_use_the_surest_edition_on_a_merged_tile() {
    let mut scan = tile("a", "Cover Art Archive");
    assert_eq!(sources(&scan), "Cover Art Archive");
    assert_eq!(details(&scan), "");
    scan.sources.extend(tile("b", "Discogs").sources);
    assert_eq!(sources(&scan), "Cover Art Archive · Discogs");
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
    assert_eq!(sources(&scan), "Files");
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
