//! Which albums are identified first, as nobody is asked for a cover before that.

use super::*;
use crate::identifying;

/// Album 1 has a cover, 2 has one that was found, 3 has one hidden, 4 has none and 5 has a
/// small one. They were played in that order, 1 the most.
fn five(lookups: Lookups) -> Rig {
    let fakes = Fakes::start();
    for n in 1..=5 {
        fakes.describes(n, "CD");
    }
    let rig = Rig::over(fakes, lookups, "", |music| {
        for n in 1..=5 {
            write_tagged(music, &format!("Album {n}"), &release_id(n));
        }
        for (n, side) in [(1, 300), (5, 200)] {
            let cover = music.join(format!("Album {n}/cover.png"));
            std::fs::write(cover, png_of(RED, (side, side))).unwrap();
        }
    });
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    db.execute_batch(
        "UPDATE release SET plays = 10 - CAST(substr(display_title, 7) AS INTEGER);
         INSERT INTO artwork_display
           (subject_kind, subject_key, entity_id, override_own, image_id, source, reference,
            edition_unsure, shown_at_ms, rev)
         SELECT 'album_cover', id, id, display_title = 'Album 3',
           iif(display_title = 'Album 2', (SELECT min(id) FROM image), NULL),
           iif(display_title = 'Album 2', 'tin', NULL),
           iif(display_title = 'Album 2', 'tin', NULL), 0, 0, 1
         FROM release WHERE display_title IN ('Album 2', 'Album 3')",
    )
    .unwrap();
    rig
}

impl Rig {
    /// The albums whose release MusicBrainz was asked about, in order.
    fn identified(&self) -> Vec<u32> {
        let seen = self.fakes.musicbrainz.seen().into_iter();
        let number = |path: &str| (1..=5).find(|n| path.contains(&release_id(*n)));
        seen.filter_map(|seen| number(&seen.path)).collect()
    }

    async fn identifies(&mut self, order: [u32; 5]) {
        self.start();
        self.settled().await;
        assert_eq!(self.identified(), order);
        self.stop().await;
    }
}

/// Each is asked about once, whatever the order.
#[tokio::test]
async fn album_without_a_cover_goes_first() {
    five(ON).identifies([4, 5, 1, 2, 3]).await;
}

#[tokio::test]
async fn plays_alone_count_where_nobody_is_asked_for_covers() {
    let nobody = Lookups {
        coverartarchive: false,
        itunes: false,
        discogs: false,
        ..ON
    };
    five(nobody).identifies([1, 2, 3, 4, 5]).await;
}

#[tokio::test]
async fn album_in_focus_goes_before_one_without_a_cover() {
    let mut rig = five(ON);
    rig.focus(2);
    rig.identifies([2, 4, 5, 1, 3]).await;
}

/// What failed waits for all that did not, and then the longest wait ends first.
#[tokio::test]
async fn failed_album_without_a_cover_holds_up_no_other() {
    let mut rig = five(ON);
    identifying::plan(&rig.core, &policy("")).unwrap();
    for n in [1, 4] {
        let release = rig.page(n).release_id;
        let left = |library: &LibraryStore| identifying::left(&rig.core, library).unwrap();
        let left = rig.core.with_library(|_, library| left(library));
        let need = left.flatten().unwrap().remove(&release.into()).unwrap();
        let attempts = &rig.core.reconciler().attempts;
        attempts.failed(&rig.core, &need, "bad".to_owned()).await;
        rig.pass_time(Duration::from_secs(60)).await;
    }
    rig.pass_time(Duration::from_secs(3_601)).await;
    rig.identifies([5, 2, 3, 1, 4]).await;
}

#[tokio::test]
async fn cover_shows_before_albums_that_have_one_are_identified() {
    let mut rig = five(ON);
    let front = format!("release/{}", release_id(4));
    rig.fakes.has_fronts(&front, &[("4", GREEN)]);
    let held = rig.fakes.musicbrainz.hold(&release_id(1));
    rig.start();
    until("asked about album 1", || rig.identified().contains(&1)).await;
    assert_eq!(rig.identified(), [4, 5, 1]);
    // Reading its credits stores what is decided, which otherwise takes half a minute.
    rig.call("albums.credits", json!({"ref": rig.tile(4)["ref"]}));
    until("covered", || rig.source(4).is_some()).await;
    assert_eq!(rig.identified(), [4, 5, 1]);
    drop(held);
    rig.stop().await;
}
