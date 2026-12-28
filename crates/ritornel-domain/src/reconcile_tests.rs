//! The rules that join artists and albums, through whole resolutions.

use crate::catalog;
use crate::key::{ArtistIdKey, ReleaseKey, SourceItemKey};
use crate::library::{
    ArtistKeyKind, CreditedArtist, ExistingArtistKey, Kind, Matched, Ref, Resolution,
};
use crate::reconcile;
use crate::tests::{File, World, file, redirects};

const TRIO: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER: &str = "00000000-0000-4000-8000-0000000000a2";

/// The one song of an album by an artist, in a folder of its own.
fn album(number: i64, title: &'static str, artist: &str) -> File {
    let path: &'static str = Box::leak(format!("{title}/{number}.flac").into_boxed_str());
    file(path, number)
        .song(&format!("Song {number}"), artist, 200)
        .on(title, None, 1)
        .by(artist)
}

fn tagged(of: File, id: &str) -> File {
    of.with(|facts| {
        facts.artist_mbids = vec![id.to_owned()];
        facts.album_artist_mbids = vec![id.to_owned()];
    })
}

fn row(world: &World, value: &str) -> ArtistIdKey {
    let mut keys = world.library.artist_keys.iter();
    keys.find(|entry| entry.value == value).unwrap().artist
}

/// The release that a file is on now.
fn release_of(world: &World, item: SourceItemKey) -> ReleaseKey {
    let mut items = world.library.items.iter();
    let current = items.find(|of| of.id == item).unwrap().current.unwrap();
    world.library.appearances[&current.appearance.unwrap()]
        .1
        .unwrap()
}

fn credited(name: &str, id: &str) -> CreditedArtist {
    CreditedArtist {
        name: name.to_owned(),
        own_name: None,
        placeholder: false,
        mbid: Some(id.to_owned()),
    }
}

/// Matches the release that a file is on to one by this artist.
fn matched(world: &mut World, item: SourceItemKey, of: &str, (name, id): (&str, &str)) {
    let release = release_of(world, item);
    let to = Matched {
        release: Some(of.to_owned()),
        album: Some(format!("album of {of}")),
    };
    world.library.matched.insert(release, to);
    let artists = vec![credited(name, id)];
    world.library.credited.insert(of.to_owned(), artists);
}

/// The artist that each album is by: their row's name.
fn by(resolution: &Resolution) -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = resolution
        .releases
        .iter()
        .map(|release| {
            let credit = &resolution.credits[release.credit.unwrap()];
            let mut artist = resolution.artists[credit.names[0].0].r;
            if let Ref::Row(row) = artist {
                let mut led = redirects(resolution).into_iter();
                artist = led
                    .find(|(from, _)| *from == row)
                    .map_or(artist, |(_, to)| to);
            }
            let mut artists = resolution.artists.iter();
            let shown = artists.find(|of| of.r == artist).unwrap();
            let id = shown.mbid.as_deref().map_or("", |id| &id[id.len() - 2..]);
            let name = format!("{}{}{id}", shown.name, if id.is_empty() { "" } else { " " });
            (release.title.clone().unwrap(), name)
        })
        .collect();
    all.sort();
    all
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    let of = of.iter();
    of.map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

/// Settles, and shows that another resolve changes nothing.
fn settled(world: &mut World) -> Resolution {
    world.settle();
    let resolution = world.settle();
    world.assert_settled();
    resolution
}

/// Two spellings, each with an album that is matched to one by the same artist.
fn two_spellings() -> (World, [SourceItemKey; 2]) {
    let mut world = World::default();
    let files = [
        world.add(album(1, "Low Field", "Moss Trio")),
        world.add(album(2, "Tin Weather", "The Moss Trio")),
    ];
    world.settle();
    for (file, of) in files.into_iter().zip(["r1", "r2"]) {
        matched(&mut world, file, of, ("The Moss Trio", TRIO));
    }
    (world, files)
}

mod names {
    use super::*;

    #[test]
    fn article_after_a_comma_leads_to_the_name_with_it_first() {
        let mut world = World::default();
        world.add(album(1, "Low Field", "Moss Trio, The"));
        world.add(album(2, "Tin Weather", "The Moss Trio"));
        // The other name has a row from the first scan on.
        let first = world.settle();
        assert_eq!(first.artists.len(), 2);
        let resolution = settled(&mut world);
        let both = [
            ("Low Field", "The Moss Trio"),
            ("Tin Weather", "The Moss Trio"),
        ];
        assert_eq!(by(&resolution), pairs(&both));
        let (from, to) = (row(&world, "moss trio the"), row(&world, "the moss trio"));
        assert_eq!(redirects(&resolution), [(from, Ref::Row(to))]);
    }

    #[test]
    fn text_alone_joins_no_other_spellings() {
        for (one, other) in [
            ("Mossé Trio", "Mosse Trio"),
            ("Moss Trio", "The Moss Trio"),
            ("Vane, Iris", "Iris Vane"),
            ("MossTrio", "Moss Trio"),
            ("Moss Trio, The", "Moss Trio"),
        ] {
            let mut world = World::default();
            world.add(album(1, "Low Field", one));
            world.add(album(2, "Tin Weather", other));
            assert_eq!(redirects(&settled(&mut world)), [], "{one} / {other}");
        }
    }

    /// `Moss Trio, The` is `The Moss Trio`, which a match makes `Moss Trio` in turn.
    #[test]
    fn name_that_leads_to_a_name_of_another_leads_to_that_one() {
        let mut world = World::default();
        world.add(album(1, "Low Field", "Moss Trio, The"));
        let two = world.add(album(2, "Tin Weather", "The Moss Trio"));
        let three = world.add(album(3, "Salt Road", "Moss Trio"));
        world.settle();
        for (file, of) in [(two, "r2"), (three, "r3")] {
            matched(&mut world, file, of, ("Moss Trio", TRIO));
        }
        let to = Ref::Row(row(&world, "moss trio"));
        for _ in 0..2 {
            let resolution = settled(&mut world);
            assert!(by(&resolution).iter().all(|(_, name)| name == "Moss Trio"));
            assert!(redirects(&resolution).iter().all(|(_, end)| *end == to));
            assert_eq!(redirects(&resolution).len(), 2);
        }
        // One of them kept apart from the last takes the first with it.
        let [one, last] = ["the moss trio", "moss trio"].map(|key| row(&world, key));
        world.library.noes.artists_apart = vec![(one, last)];
        let parted = [
            ("Low Field", "The Moss Trio"),
            ("Salt Road", "Moss Trio"),
            ("Tin Weather", "The Moss Trio"),
        ];
        assert_eq!(by(&settled(&mut world)), pairs(&parted));
    }

    #[test]
    fn article_joins_no_artists_of_two_ids() {
        let mut world = World::default();
        let one = world.add(album(1, "Low Field", "Moss Trio, The"));
        let other = world.add(album(2, "Tin Weather", "The Moss Trio"));
        world.settle();
        matched(&mut world, one, "r1", ("The Moss Trio", TRIO));
        matched(&mut world, other, "r2", ("The Moss Trio", OTHER));
        assert_eq!(redirects(&settled(&mut world)), []);
    }

    /// The name with the article first is of two artists, or of another than this one.
    #[test]
    fn article_leads_to_nobody_that_the_ids_do_not_agree_on() {
        let mut world = World::default();
        let titles = ["Low Field", "Tin Weather", "Salt Road"];
        let names = ["The Moss Trio", "The Moss Trio", "Moss Trio, The"];
        let files = [0, 1, 2].map(|at| world.add(album(at as i64 + 1, titles[at], names[at])));
        world.settle();
        let third = "00000000-0000-4000-8000-0000000000a3";
        for (at, id) in [TRIO, OTHER, third].into_iter().enumerate() {
            matched(
                &mut world,
                files[at],
                &format!("r{at}"),
                ("The Moss Trio", id),
            );
        }
        assert_eq!(redirects(&settled(&mut world)), []);
        // Nor when nothing says which of the two it is.
        let release = release_of(&world, files[2]);
        world.library.matched.remove(&release);
        assert_eq!(redirects(&settled(&mut world)), []);

        let mut world = World::default();
        world.add(tagged(album(1, "Low Field", "The Moss Trio"), TRIO));
        world.add(album(2, "Tin Weather", "The Moss Trio"));
        let comma = world.add(album(3, "Salt Road", "Moss Trio, The"));
        world.settle();
        matched(&mut world, comma, "r3", ("The Moss Trio", OTHER));
        let resolution = settled(&mut world);
        let from = row(&world, "moss trio the");
        assert!(redirects(&resolution).iter().all(|(led, _)| *led != from));
    }

    /// Nor does a sort name, which files give the one artist and matches say is another.
    #[test]
    fn sort_name_leads_to_nobody_that_the_ids_do_not_agree_on() {
        let mut world = World::default();
        world.add(tagged(album(1, "Low Field", "The Moss Trio"), TRIO));
        world.add(album(2, "Tin Weather", "The Moss Trio"));
        let comma = world.add(album(3, "Salt Road", "Moss Trio, The"));
        world.settle();
        world.library.items[0].facts.artist_sort = Some("Moss Trio, The".to_owned());
        let from = row(&world, "moss trio the");
        let leads = |world: &mut World| {
            let resolution = settled(world);
            redirects(&resolution).iter().any(|(led, _)| *led == from)
        };
        assert!(leads(&mut world));
        matched(&mut world, comma, "r3", ("The Moss Trio", OTHER));
        assert!(!leads(&mut world));
        matched(&mut world, comma, "r3", ("The Moss Trio", TRIO));
        assert!(leads(&mut world));
    }

    /// The name that it would lead to goes on to an artist of another ID.
    #[test]
    fn article_leads_to_no_other_id_through_a_sort_name() {
        let mut world = World::default();
        let trio = tagged(album(1, "Low Field", "Trio The Moss"), TRIO);
        world.add(trio.with(|facts| facts.artist_sort = Some("The Moss Trio".to_owned())));
        world.add(album(2, "Tin Weather", "The Moss Trio"));
        let comma = world.add(album(3, "Salt Road", "Moss Trio, The"));
        world.settle();
        matched(&mut world, comma, "r3", ("The Moss Trio", OTHER));
        let resolution = settled(&mut world);
        let from = row(&world, "moss trio the");
        assert!(redirects(&resolution).iter().all(|(led, _)| *led != from));
    }

    /// Neither of two steps says that they are one, and so do not both together. The sort
    /// name is there from the start, or comes once the others are joined.
    #[test]
    fn sort_name_and_article_join_no_two_ids_between_them() {
        for comes_later in [false, true] {
            let mut world = World::default();
            let trio = world.add(tagged(album(1, "Low Field", "The Moss Trio"), TRIO));
            world.add(album(2, "Tin Weather", "Moss Trio, The"));
            let other = world.add(album(3, "Salt Road", "Trio, The Moss"));
            let sorted = |world: &mut World| {
                let sort = Some("Trio, The Moss".to_owned());
                world.library.items[1].facts.artist_sort = sort;
            };
            if !comes_later {
                sorted(&mut world);
            }
            world.settle();
            matched(&mut world, other, "r3", ("Trio, The Moss", OTHER));
            if comes_later {
                settled(&mut world);
                sorted(&mut world);
            }
            for _ in 0..2 {
                let resolution = settled(&mut world);
                let artist_of = |item| {
                    let release = resolution.releases.iter();
                    let of = Ref::Row(release_of(&world, item));
                    let credit = release.clone().find(|out| out.r == of).unwrap().credit;
                    resolution.credits[credit.unwrap()].names[0].0
                };
                assert_ne!(artist_of(trio), artist_of(other), "{comes_later}");
            }
        }
    }

    /// What a person merged counts on the way, too.
    #[test]
    fn rules_join_no_other_id_to_what_a_person_merged() {
        let mut world = World::default();
        world.add(tagged(album(1, "Low Field", "Iris Vane"), TRIO));
        world.add(album(2, "Tin Weather", "The Moss Trio"));
        let comma = world.add(album(3, "Salt Road", "Moss Trio, The"));
        world.settle();
        let rows = [TRIO, "the moss trio", "moss trio the"].map(|key| row(&world, key));
        world.library.artist_merges.insert(rows[1], rows[0]);
        assert_eq!(redirects(&settled(&mut world)).len(), 2);
        matched(&mut world, comma, "r3", ("The Moss Trio", OTHER));
        let led = redirects(&settled(&mut world));
        assert_eq!(led, [(rows[1], Ref::Row(rows[0]))]);
        matched(&mut world, comma, "r3", ("The Moss Trio", TRIO));
        assert_eq!(redirects(&settled(&mut world)).len(), 2);
    }

    /// A person made artists of two IDs one. That is of those two, and says nothing of a
    /// third name, which would lead there by its article, a sort name or its match.
    #[test]
    fn rules_join_nothing_to_two_ids_that_a_person_merged() {
        for (name, is_matched) in [
            ("Moss Trio, The", true),
            ("Moss Trio, The", false),
            ("Trio The Moss", true),
            ("Trio The Moss", false),
            ("Moss Trio", true),
        ] {
            let mut world = World::default();
            world.add(tagged(album(1, "Low Field", "Iris Vane"), OTHER));
            let the = album(2, "Tin Weather", "The Moss Trio");
            let the = world.add(the.with(|facts| {
                facts.artist_sort = Some("Trio The Moss".to_owned());
            }));
            let third = world.add(album(3, "Salt Road", name));
            world.settle();
            matched(&mut world, the, "r2", ("The Moss Trio", TRIO));
            if is_matched {
                matched(&mut world, third, "r3", (name, TRIO));
            }
            // It leads to the one name for as long as that is of one ID.
            let by = |world: &mut World| {
                let resolution = settled(world);
                let [the, third] = [the, third].map(|item| {
                    let of = Ref::Row(release_of(world, item));
                    let mut releases = resolution.releases.iter();
                    let credit = releases.find(|out| out.r == of).unwrap().credit;
                    let artist = resolution.credits[credit.unwrap()].names[0].0;
                    let row = resolution.artists[artist].r;
                    let led = redirects(&resolution).into_iter();
                    let mut led = led.filter(|(from, _)| Ref::Row(*from) == row);
                    led.next().map_or(row, |(_, to)| to)
                });
                (the, third)
            };
            let (one, other) = by(&mut world);
            assert_eq!(one, other, "{name} {is_matched}");
            let rows = world.library.artist_keys.iter();
            let of = |value: &str| rows.clone().find(|key| key.value == value).unwrap().artist;
            let (the_row, iris) = (of("the moss trio"), of(OTHER));
            world.library.artist_merges.insert(the_row, iris);
            let (one, other) = by(&mut world);
            assert_eq!(one, Ref::Row(iris), "{name} {is_matched}");
            assert_ne!(other, one, "{name} {is_matched}");
        }
    }

    #[test]
    fn article_leads_to_a_name_that_files_only_give_with_an_id() {
        let mut world = World::default();
        world.add(tagged(album(1, "Low Field", "The Moss Trio"), TRIO));
        world.add(album(2, "Tin Weather", "Moss Trio, The"));
        let resolution = settled(&mut world);
        let both = [
            ("Low Field", "The Moss Trio a1"),
            ("Tin Weather", "The Moss Trio a1"),
        ];
        assert_eq!(by(&resolution), pairs(&both));
    }

    /// A compilation of two artists by this one.
    fn compilation(world: &mut World, title: &'static str, by: &str) {
        for (number, artist) in [(1, "Iris Vane"), (2, "Orla Finch")] {
            let at = world.library.items.len() as i64 + number;
            let song = album(at, title, artist).by(by);
            world.add(song.with(|facts| facts.track = Some(number)));
        }
    }

    #[test]
    fn compilations_of_various_are_by_various_artists() {
        let mut world = World::default();
        compilation(&mut world, "Harbour Nights", "VA");
        compilation(&mut world, "Paper Tides", "Various");
        let resolution = settled(&mut world);
        let both = [
            ("Harbour Nights", "Various Artists"),
            ("Paper Tides", "Various Artists"),
        ];
        assert_eq!(by(&resolution), pairs(&both));
        // The credit is as it was written.
        let credit = resolution.releases[0].credit.unwrap();
        assert_ne!(resolution.credits[credit].text, "Various Artists");
    }

    #[test]
    fn band_called_va_is_no_various_artists() {
        let mut world = World::default();
        compilation(&mut world, "Harbour Nights", "VA");
        world.add(album(9, "Low Field", "VA"));
        let resolution = settled(&mut world);
        assert_eq!(redirects(&resolution), []);
        // Nor is one that has an ID.
        let mut world = World::default();
        compilation(&mut world, "Harbour Nights", "VA");
        for item in &mut world.library.items {
            item.facts.album_artist_mbids = vec![TRIO.to_owned()];
        }
        let resolution = settled(&mut world);
        assert_eq!(by(&resolution), pairs(&[("Harbour Nights", "VA a1")]));
    }
}

mod matches {
    use super::*;

    #[test]
    fn spellings_of_one_id_are_one_artist_for_as_long_as_the_matches_stand() {
        let (mut world, files) = two_spellings();
        let resolution = settled(&mut world);
        let both = [
            ("Low Field", "The Moss Trio"),
            ("Tin Weather", "The Moss Trio"),
        ];
        assert_eq!(by(&resolution), pairs(&both));
        let (short, long) = (row(&world, "moss trio"), row(&world, "the moss trio"));
        assert_eq!(redirects(&resolution), [(short, Ref::Row(long))]);

        // What the redirect made of the credits is no evidence: each further resolve
        // still finds it by the names as they are written.
        for _ in 0..3 {
            assert_eq!(redirects(&settled(&mut world)), [(short, Ref::Row(long))]);
        }
        let release = release_of(&world, files[0]);
        world.library.matched.remove(&release);
        assert_eq!(redirects(&settled(&mut world)), []);
        assert_eq!(row(&world, "moss trio"), short);
    }

    #[test]
    fn other_names_of_one_id_stay_apart() {
        let mut world = World::default();
        let one = world.add(album(1, "Low Field", "Moss Trio"));
        let other = world.add(album(2, "Tin Weather", "Iris Vane"));
        world.settle();
        matched(&mut world, one, "r1", ("Moss Trio", TRIO));
        matched(&mut world, other, "r2", ("Iris Vane", TRIO));
        assert_eq!(redirects(&settled(&mut world)), []);
        // Neither does a name join that is not the credited artist's.
        matched(&mut world, other, "r2", ("Moss Trio", TRIO));
        assert_eq!(redirects(&settled(&mut world)), []);
    }

    #[test]
    fn name_joins_the_artist_whom_files_give_its_id() {
        let mut world = World::default();
        let one = world.add(album(1, "Low Field", "Moss Trio"));
        world.add(tagged(album(2, "Tin Weather", "The Moss Trio"), TRIO));
        world.settle();
        matched(&mut world, one, "r1", ("The Moss Trio", TRIO));
        let resolution = settled(&mut world);
        let to = Ref::Row(row(&world, TRIO));
        assert_eq!(redirects(&resolution), [(row(&world, "moss trio"), to)]);
    }

    #[test]
    fn one_name_of_two_artists_is_each_on_their_own_releases() {
        let mut world = World::default();
        let titles = ["Low Field", "Tin Weather", "Salt Road"];
        let files = [1, 2, 3].map(|at| world.add(album(at, titles[at as usize - 1], "Moss Trio")));
        world.settle();
        let name = row(&world, "moss trio");
        matched(&mut world, files[0], "r1", ("Moss Trio", TRIO));
        matched(&mut world, files[1], "r2", ("Moss Trio", OTHER));
        let resolution = settled(&mut world);
        // The first keeps the row, with what no match tells of. The other has their own.
        let split = [
            ("Low Field", "Moss Trio"),
            ("Salt Road", "Moss Trio"),
            ("Tin Weather", "Moss Trio a2"),
        ];
        assert_eq!(by(&resolution), pairs(&split));
        assert_eq!(row(&world, "moss trio"), name);
        let other = row(&world, OTHER);
        assert_ne!(other, name);

        // It is by the release, so a tag written since moves nothing.
        world.library.items[1].facts.title = Some("Relay".to_owned());
        assert_eq!(by(&settled(&mut world)), pairs(&split));

        // A person may still say that they are one.
        world.library.artist_merges.insert(other, name);
        let resolution = settled(&mut world);
        assert_eq!(redirects(&resolution), [(other, Ref::Row(name))]);
        world.library.artist_merges.clear();
        assert_eq!(by(&settled(&mut world)), pairs(&split));

        // Without the match all are by the one name again.
        let release = release_of(&world, files[1]);
        world.library.matched.remove(&release);
        let one = titles.map(|title| (title, "Moss Trio"));
        let mut one = pairs(&one);
        one.sort();
        assert_eq!(by(&settled(&mut world)), one);
    }

    #[test]
    fn name_that_files_give_one_id_is_another_where_its_match_says_so() {
        let mut world = World::default();
        world.add(tagged(album(1, "Low Field", "Moss Trio"), TRIO));
        let other = world.add(album(2, "Tin Weather", "Moss Trio"));
        world.add(album(3, "Salt Road", "Moss Trio"));
        world.settle();
        matched(&mut world, other, "r2", ("Moss Trio", OTHER));
        let resolution = settled(&mut world);
        let split = [
            ("Low Field", "Moss Trio a1"),
            ("Salt Road", "Moss Trio a1"),
            ("Tin Weather", "Moss Trio a2"),
        ];
        assert_eq!(by(&resolution), pairs(&split));
    }
}

mod precedence {
    use super::*;

    #[test]
    fn kept_apart_goes_before_a_match_and_a_merge() {
        let (mut world, _) = two_spellings();
        settled(&mut world);
        let (short, long) = (row(&world, "moss trio"), row(&world, "the moss trio"));
        world.library.noes.artists_apart = vec![(long, short)];
        assert_eq!(redirects(&settled(&mut world)), []);
        world.library.artist_merges.insert(short, long);
        assert_eq!(redirects(&settled(&mut world)), []);
        // Undone, the merge holds.
        world.library.noes.artists_apart.clear();
        assert_eq!(redirects(&settled(&mut world)), [(short, Ref::Row(long))]);
    }

    /// The ID is new, so the artist whom both would lead to has no row yet.
    #[test]
    fn kept_apart_holds_when_files_first_give_both_one_id() {
        let mut world = World::default();
        world.add(album(1, "Low Field", "Moss Trio"));
        world.add(album(2, "Tin Weather", "Iris Vane"));
        world.settle();
        let (trio, iris) = (row(&world, "moss trio"), row(&world, "iris vane"));
        world.library.noes.artists_apart = vec![(trio, iris)];
        world.add(tagged(album(3, "Salt Road", "Moss Trio"), TRIO));
        world.add(tagged(album(4, "Copper", "Iris Vane"), TRIO));
        let first = world.settle();
        assert_eq!(redirects(&first).len(), 1, "{:?}", redirects(&first));
        // One resolve is enough.
        world.assert_settled();
        assert_eq!(redirects(&world.settle()).len(), 1);
    }

    #[test]
    fn kept_apart_holds_through_a_third_name() {
        let (mut world, _) = two_spellings();
        let third = world.add(album(3, "Salt Road", "Moss Trio, The"));
        world.settle();
        matched(&mut world, third, "r3", ("The Moss Trio", TRIO));
        settled(&mut world);
        let [short, long, comma] =
            ["moss trio", "the moss trio", "moss trio the"].map(|key| row(&world, key));
        world.library.noes.artists_apart = vec![(short, comma)];
        // The third may go to the second, and then the first may not.
        let led = redirects(&settled(&mut world));
        assert_eq!(led.len(), 1, "{led:?}");
        assert!(led[0].1 == Ref::Row(long) && [short, comma].contains(&led[0].0));
    }

    #[test]
    fn two_ids_in_the_files_go_before_a_merge() {
        let mut world = World::default();
        world.add(tagged(album(1, "Low Field", "Moss Trio"), TRIO));
        world.add(tagged(album(2, "Tin Weather", "Moss Trio"), OTHER));
        world.settle();
        let (one, other) = (row(&world, TRIO), row(&world, OTHER));
        world.library.artist_merges.insert(one, other);
        assert_eq!(redirects(&settled(&mut world)), []);
        // An ID that no file gives any more is none in the way.
        world.library.items[0].facts.artist_mbids.clear();
        world.library.items[0].facts.album_artist_mbids.clear();
        let resolution = settled(&mut world);
        assert!(redirects(&resolution).contains(&(one, Ref::Row(other))));
    }

    #[test]
    fn merge_goes_before_a_match() {
        let (mut world, _) = two_spellings();
        world.add(album(3, "Salt Road", "Iris Vane"));
        world.settle();
        let (short, iris) = (row(&world, "moss trio"), row(&world, "iris vane"));
        world.library.artist_merges.insert(short, iris);
        assert_eq!(redirects(&settled(&mut world)), [(short, Ref::Row(iris))]);
    }

    #[test]
    fn row_with_an_id_is_not_moved_by_a_match() {
        let (mut world, _) = two_spellings();
        let short = row(&world, "moss trio");
        world.library.artist_keys.push(ExistingArtistKey {
            kind: ArtistKeyKind::Mbid,
            value: OTHER.to_owned(),
            artist: short,
            normalizer_version: None,
        });
        assert_eq!(redirects(&settled(&mut world)), []);
    }
}

mod albums {
    use super::*;

    /// A copy of an album of three songs, or some of them, in a folder of its own.
    fn copy(
        world: &mut World,
        (folder, title): (&str, &str),
        songs: &[i64],
        audio: i64,
    ) -> SourceItemKey {
        let mut first = None;
        for song in songs {
            let path: &'static str = Box::leak(format!("{folder}/{song}.flac").into_boxed_str());
            let of = file(path, audio + song)
                .song(&format!("Song {song}"), "Moss Trio", 150 + 10 * song)
                .on(title, None, *song)
                .by("Moss Trio");
            first.get_or_insert(world.add(of));
        }
        first.unwrap()
    }

    fn same_album(world: &mut World, files: &[SourceItemKey]) {
        for (at, file) in files.iter().enumerate() {
            let release = release_of(world, *file);
            let to = Matched {
                release: Some(format!("r{at}")),
                album: Some("one album".to_owned()),
            };
            world.library.matched.insert(release, to);
        }
    }

    #[test]
    fn copies_matched_to_one_album_are_one_group_that_shows_the_best() {
        let mut world = World::default();
        let lossy = copy(&mut world, ("A", "Tin Weather Vol. 2"), &[1, 2, 3], 10);
        let whole = copy(&mut world, ("B", "Tin Weather Volume Two"), &[1, 2, 3], 20);
        let part = copy(&mut world, ("C", "Tin Weather (Vol 2)"), &[1, 2], 30);
        for item in world.library.items.iter_mut().take(3) {
            item.lossless = false;
        }
        assert_eq!(world.settle().groups.len(), 3);
        same_album(&mut world, &[lossy, whole, part]);
        let resolution = settled(&mut world);
        assert_eq!((resolution.groups.len(), resolution.releases.len()), (1, 3));
        let shown = resolution.groups[0].display_release.unwrap();
        let best = Ref::Row(release_of(&world, whole));
        assert_eq!(resolution.releases[shown].r, best);

        // Kept separate, that one goes and the others stay.
        let items = |from: usize, to: usize| {
            let items = world.library.items[from..to].iter();
            items.map(|item| item.id).collect::<Vec<_>>()
        };
        let apart = vec![(items(0, 3), items(3, 6)), (items(0, 3), items(6, 8))];
        world.library.noes.apart = apart;
        assert_eq!(settled(&mut world).groups.len(), 2);
        world.library.noes.apart.clear();
        assert_eq!(settled(&mut world).groups.len(), 1);
    }

    #[test]
    fn albums_with_no_track_in_common_stay_two() {
        let mut world = World::default();
        let one = copy(&mut world, ("A", "Tin Weather"), &[1, 2, 3], 10);
        let other = copy(&mut world, ("B", "Tin Weather Demos"), &[4, 5, 6], 20);
        world.settle();
        same_album(&mut world, &[one, other]);
        assert_eq!(settled(&mut world).groups.len(), 2);
        // Also where the files say that they are one album.
        for item in &mut world.library.items {
            item.facts.release_group_mbid = Some("one album".to_owned());
        }
        assert_eq!(settled(&mut world).groups.len(), 2);
        // But not where a person says so.
        for item in &mut world.library.items {
            item.held = vec!["mb_release_group"];
        }
        assert_eq!(settled(&mut world).groups.len(), 1);
    }

    /// Whatever they are called: one may be a bonus disc of the other that nothing says
    /// is one release with it.
    #[test]
    fn one_title_and_album_id_are_two_albums_with_no_track_in_common() {
        for title in [
            "Tin Weather",
            "Tin Weather [Bonus Disc]",
            "Tin Weather (Deluxe Edition)",
        ] {
            let mut world = World::default();
            copy(&mut world, ("A", "Tin Weather"), &[1, 2], 10);
            copy(&mut world, ("B", title), &[4, 5], 20);
            for (at, item) in world.library.items.iter_mut().enumerate() {
                item.facts.release_group_mbid = Some("one album".to_owned());
                item.facts.release_mbid = Some(format!("edition {}", at / 2));
                item.facts.disc = Some(at as i64 / 2 + 1);
            }
            let resolution = settled(&mut world);
            assert_eq!(resolution.releases.len(), 2, "{title}");
            assert_eq!(resolution.groups.len(), 2, "{title}");
        }
    }

    #[test]
    fn editions_whose_files_name_one_album_need_only_one_track_in_common() {
        let mut world = World::default();
        copy(&mut world, ("A", "Tin Weather"), &[1, 2, 3], 10);
        copy(&mut world, ("B", "Tin Weather Reissue"), &[3, 4, 5], 20);
        for item in &mut world.library.items {
            item.facts.release_group_mbid = Some("one album".to_owned());
        }
        assert_eq!(settled(&mut world).groups.len(), 1);
        // Without titles nothing says that they are two.
        for item in &mut world.library.items {
            item.facts.title = None;
            item.facts.title_inferred = None;
        }
        assert_eq!(settled(&mut world).groups.len(), 1);
    }

    #[test]
    fn album_id_in_the_files_goes_before_that_of_a_match() {
        let mut world = World::default();
        let one = copy(&mut world, ("A", "Tin Weather Vol. 2"), &[1, 2, 3], 10);
        let other = copy(&mut world, ("B", "Tin Weather Volume Two"), &[1, 2, 3], 20);
        for item in world.library.items.iter_mut().take(3) {
            item.facts.release_group_mbid = Some("another album".to_owned());
        }
        world.settle();
        same_album(&mut world, &[one, other]);
        assert_eq!(settled(&mut world).groups.len(), 2);
    }

    /// Two folders, put together as the discs of one release.
    fn set() -> (World, [Vec<SourceItemKey>; 2]) {
        let mut world = World::default();
        copy(&mut world, ("Tin/One", "Tin Weather"), &[1, 2], 10);
        copy(&mut world, ("Tin/Two", "Copper Hours"), &[3, 4, 5], 20);
        world.settle();
        let ids: Vec<SourceItemKey> = world.library.items.iter().map(|item| item.id).collect();
        (world, [ids[..2].to_vec(), ids[2..].to_vec()])
    }

    /// As the catalog does with a stored set.
    fn assemble(world: &mut World, discs: &[Vec<SourceItemKey>; 2]) -> bool {
        let discs = (1..).zip(discs.iter().cloned()).collect();
        let Some(set) = reconcile::disc_set(&world.library, "r1", discs) else {
            return false;
        };
        for (disc, files) in &set.discs {
            for item in &mut world.library.items {
                if files.contains(&item.id) {
                    item.facts.disc = Some(*disc);
                    item.facts.release_mbid = Some("r1".to_owned());
                    item.held = vec!["mb_release", "disc_number"];
                }
            }
        }
        world.library.disc_sets = vec![set];
        true
    }

    #[test]
    fn disc_set_is_one_release_called_what_its_first_disc_is() {
        let (mut world, discs) = set();
        let before: Vec<_> = discs
            .iter()
            .map(|disc| release_of(&world, disc[0]))
            .collect();
        assert!(assemble(&mut world, &discs));
        let resolution = settled(&mut world);
        assert_eq!((resolution.groups.len(), resolution.releases.len()), (1, 1));
        assert_eq!(resolution.releases[0].title.as_deref(), Some("Tin Weather"));
        let mut places: Vec<_> = resolution
            .appearances
            .iter()
            .map(|of| (of.disc, of.track))
            .collect();
        places.sort();
        let on = |disc, track| (Some(disc), Some(track));
        assert_eq!(places, [on(1, 1), on(1, 2), on(2, 3), on(2, 4), on(2, 5)]);

        // Split, each disc is the release that it was.
        world.library.disc_sets.clear();
        for item in &mut world.library.items {
            item.facts.disc = None;
            item.facts.release_mbid = None;
            item.held.clear();
        }
        world.library.noes.apart = vec![(discs[0].clone(), discs[1].clone())];
        assert!(
            reconcile::disc_set(
                &world.library,
                "r1",
                vec![(1, discs[0].clone()), (2, discs[1].clone()),]
            )
            .is_none()
        );
        settled(&mut world);
        let after: Vec<_> = discs
            .iter()
            .map(|disc| release_of(&world, disc[0]))
            .collect();
        assert_eq!(after, before);
    }

    /// Edits of both keep them two releases, and each is called what its files say.
    #[test]
    fn disc_set_that_edits_keep_apart_blanks_neither() {
        let (mut world, discs) = set();
        for (disc, date) in discs.iter().zip(["1991", "1992"]) {
            let release = release_of(&world, disc[0]);
            world.edit(Kind::Release, release, "date", date);
        }
        assert!(assemble(&mut world, &discs));
        let resolution = settled(&mut world);
        let mut titles: Vec<_> = resolution
            .releases
            .iter()
            .map(|of| (of.title.as_deref(), of.credit.is_some()))
            .collect();
        titles.sort();
        let both = [(Some("Copper Hours"), true), (Some("Tin Weather"), true)];
        assert_eq!(titles, both);
    }

    #[test]
    fn disc_set_takes_in_a_file_that_came_to_a_disc() {
        let (mut world, discs) = set();
        let new = copy(&mut world, ("Tin/Two", "Copper Hours"), &[6], 40);
        let stray = copy(&mut world, ("Tin/Two", "Copper Hours"), &[7], 50);
        world.library.items.last_mut().unwrap().lossless = false;
        let pairs = (1..).zip(discs.iter().cloned()).collect();
        let set = reconcile::disc_set(&world.library, "r1", pairs).unwrap();
        assert!(set.discs[1].1.contains(&new));
        // A lossy copy beside a lossless disc is no part of it.
        assert!(!set.discs[1].1.contains(&stray));
        // Of one disc that is left there is no set.
        for item in world.library.items.iter_mut().take(2) {
            item.retired = true;
        }
        let pairs = (1..).zip(discs.iter().cloned()).collect();
        assert!(reconcile::disc_set(&world.library, "r1", pairs).is_none());
    }

    #[test]
    fn other_copy_with_the_release_id_takes_no_disc_of_a_set() {
        let (mut world, discs) = set();
        assert!(assemble(&mut world, &discs));
        let copied = copy(&mut world, ("Another", "Tin Weather"), &[3, 4, 5], 60);
        for item in world.library.items.iter_mut().skip(5) {
            item.facts.release_mbid = Some("r1".to_owned());
            item.facts.disc = Some(2);
        }
        settled(&mut world);
        let of_set = release_of(&world, discs[0][0]);
        assert_eq!(release_of(&world, discs[1][0]), of_set);
        assert_ne!(release_of(&world, copied), of_set);
    }

    #[test]
    fn artist_of_a_disc_set_is_known_by_its_release() {
        let (mut world, discs) = set();
        world.add(album(90, "Salt Road", "The Moss Trio"));
        world.settle();
        let last = world.library.items.last().unwrap().id;
        matched(&mut world, last, "r9", ("The Moss Trio", TRIO));
        assert!(assemble(&mut world, &discs));
        let artists = vec![credited("The Moss Trio", TRIO)];
        world.library.credited.insert("r1".to_owned(), artists);
        // Though the release is yet to be looked up as a whole.
        let resolution = settled(&mut world);
        let to = Ref::Row(row(&world, "the moss trio"));
        assert_eq!(redirects(&resolution), [(row(&world, "moss trio"), to)]);
        let keys = catalog::release_keys(&world.library);
        assert_eq!(keys[&discs[0][0]], keys[&discs[1][0]]);
    }
}
