//! Which albums credits are wanted of, and what is stored for them.

use std::collections::BTreeSet;
use std::time::Instant;

use ritornel_catalog::credit_store::{Choice, Credited, Document, Said, Subject};
use ritornel_contract::{AlbumCredits, AlbumRef, MAX_CREDITS_BYTES};
use ritornel_source::{Credit, Qualifier, Role, Scope};

use super::by_hand::{attached_match, choose, matched, open, refuse, undo};
use super::*;
use crate::LibraryStore;
use crate::album_credits::identifier;
use crate::credit_page::{Counted, Words, fill, links_in};
use crate::credit_sources::{credits_in, documents, store as keep};
use crate::invent::testing::tamper;

fn release_of(value: &str) -> Identifier {
    Identifier {
        scheme: "musicbrainz:release".to_owned(),
        value: value.to_owned(),
    }
}

/// The releases that albums are matched to.
fn wanted(library: &LibraryStore) -> Vec<String> {
    let Credited { albums, .. } = library.credited(|_| true).unwrap();
    albums.into_iter().map(|of| of.to.value).collect()
}

/// What the only release is identified by, but for what was refused.
fn only_unrefused(rig: &Rig) -> Evidence {
    Evidence {
        refused: Default::default(),
        ..only(rig)
    }
}

/// A choice goes before what was found, and what was refused is no match.
#[tokio::test]
async fn credits_are_wanted_by_the_match_in_force() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    assert_eq!(wanted(library), ["1"]);
    let chosen = choose(library, 1, release, "7").unwrap();
    assert_eq!(wanted(library), ["7"]);
    undo(library, 2, chosen).unwrap();
    assert_eq!(wanted(library), [""; 0]);

    let (rig, release) = attached_match().await;
    refuse(&rig.library, 1, release, "1").unwrap();
    assert_eq!(wanted(&rig.library), [""; 0]);
    // Nor is it one where the same match is still stored, as for files that
    // came from a release it was refused for.
    store(&rig, decided(&only_unrefused(&rig), &one()).await);
    assert_eq!(wanted(&rig.library), [""; 0]);
}

#[tokio::test]
async fn suggestion_or_tie_is_no_match() {
    let (rig, _) = matched(&attaching("disc_id.outcome = \"ask\"")).await;
    assert_eq!(wanted(&rig.library), [""; 0]);
    let two = [("1", "g"), ("2", "h")].map(|(id, of)| pressing(id, of, 1987, &[&FIRST]));
    store(&rig, decided(&only(&rig), &known(&two)).await);
    assert_eq!(wanted(&rig.library), [""; 0]);
}

/// One of no known size is not small, so nothing is wanted in its place.
#[tokio::test]
async fn album_with_a_small_cover_is_artless() {
    let (rig, _) = attached_match().await;
    tamper(
        &rig.library,
        "INSERT INTO image (id, public_uuid, content_hash, mime_type, size_bytes, rev)
         VALUES (999, randomblob(16), randomblob(32), 'image/png', 100, 1);
         UPDATE release SET display_image_id = 999",
    );
    for (width, height, is_artless) in [
        ("299", "299", true),
        ("300", "272", false),
        ("NULL", "200", false),
        ("200", "NULL", false),
        ("NULL", "NULL", false),
    ] {
        let size = format!("UPDATE image SET width = {width}, height = {height}");
        tamper(&rig.library, &size);
        let credited = rig.library.credited(|_| true).unwrap();
        assert_eq!(credited.albums.len(), 1);
        let is_so = !credited.artless.is_empty();
        assert_eq!(is_so, is_artless, "{width} x {height}");
    }
}

/// Two copies of an album share what is fetched for it, which names the one
/// that came last.
#[tokio::test]
async fn releases_of_one_match_are_one_album() {
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", "Tin Weather")]);
    rig.scan();
    files(&mut rig, "Copies", &FIRST, 40, &[("TALB", "Tin Copy")]);
    rig.scan();
    let releases = open(&rig);
    for (number, name) in [(1, "Tin Weather"), (2, "Tin Copy")] {
        choose(&rig.library, number, releases[name], "7").unwrap();
    }
    let albums = rig.library.credited(|_| true).unwrap().albums;
    let [album] = &albums[..] else {
        panic!("not one album: {albums:?}");
    };
    assert_eq!(album.release, releases["Tin Copy"]);
    assert_eq!((album.to.value.as_str(), album.choices.len()), ("7", 0));
}

fn subject(value: &str) -> Subject {
    Subject {
        source: "musicbrainz".to_owned(),
        id: release_of(value),
    }
}

fn document(value: &str, reader: u32, said: Said) -> Document {
    Document {
        of: subject(value),
        snapshot: None,
        version: reader,
        said,
    }
}

fn found(title: &str) -> Said {
    Said::Found(format!(r#"{{"title":"{title}"}}"#))
}

#[tokio::test]
async fn choice_takes_the_place_of_the_one_before() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let read = || {
        library
            .credited(|_| true)
            .unwrap()
            .albums
            .pop()
            .unwrap()
            .choices
    };
    assert!(read().is_empty());
    let store = |source: &str, documents: &[&str], basis: &str| {
        let choice = Choice {
            documents: documents.iter().copied().map(release_of).collect(),
            linked: None,
            basis: basis.to_owned(),
        };
        let stored = library.store_credit_choice(&release_of("1"), source, choice.clone(), None);
        stored.unwrap();
        (source.to_owned(), choice)
    };
    let first = store("discogs", &["5", "4"], "6");
    assert_eq!(read(), [first].into());
    // The revision tells whether it holds other documents, and not on what basis.
    let rev = || {
        let rev = library.read(|connection| {
            let rev = "SELECT rev FROM credit_album WHERE source = 'discogs'";
            Ok(connection.query_row(rev, [], |row| row.get::<_, i64>(0))?)
        });
        rev.unwrap()
    };
    let before = rev();
    let again = store("discogs", &["5", "4"], "7");
    assert_eq!((read(), rev()), ([again].into(), before));
    let second = store("discogs", &[], "7");
    assert_eq!(read(), [second.clone()].into());
    assert!(rev() > before);
    // Another source has its own, which need not be of editions.
    let choice = Choice {
        documents: vec![Identifier {
            scheme: "press:album".to_owned(),
            value: "m:9".to_owned(),
        }],
        linked: None,
        basis: "of 1 December".to_owned(),
    };
    let stored = library.store_credit_choice(&release_of("1"), "press", choice.clone(), None);
    stored.unwrap();
    assert_eq!(read(), [second, ("press".to_owned(), choice)].into());
}

/// The release leads elsewhere by now, and says so by its revision.
#[tokio::test]
async fn choice_by_a_release_that_was_replaced_is_not_stored() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let ask = |title| {
        let documents = vec![document("1", 1, found(title))];
        library.store_credit_documents(documents, |_| true).unwrap();
        let read = library.credit_document_as_asked(&subject("1")).unwrap();
        (subject("1"), read.unwrap().1.rev)
    };
    let choose = |basis: &str, made_by| {
        let choice = Choice {
            documents: vec![release_of("5")],
            linked: None,
            basis: basis.to_owned(),
        };
        let to = release_of("1");
        library
            .store_credit_choice(&to, "discogs", choice, Some(made_by))
            .unwrap()
    };
    let basis = || {
        let album = library.credited(|_| true).unwrap().albums.pop().unwrap();
        album.choices["discogs"].basis.clone()
    };
    let first = ask("Tin");
    assert!(choose("a", first.clone()));
    let second = ask("Tin Weather");
    assert!(!choose("b", first));
    assert_eq!(basis(), "a");
    assert!(choose("c", second));
    assert_eq!(basis(), "c");
}

/// Other versions of the server read what this one wrote, so the text stays as
/// it is, and may say more one day.
#[tokio::test]
async fn documents_of_a_choice_keep_their_stored_form() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let choice = Choice {
        documents: vec![release_of("5"), release_of("4")],
        linked: Some(release_of("5")),
        basis: "6".to_owned(),
    };
    let to = release_of("1");
    library
        .store_credit_choice(&to, "discogs", choice.clone(), None)
        .unwrap();
    let text = library.read(|connection| {
        let text = "SELECT documents_json FROM credit_album";
        Ok(connection.query_row(text, [], |row| row.get::<_, String>(0))?)
    });
    let stored = concat!(
        r#"[{"scheme":"musicbrainz:release","value":"5","linked":true},"#,
        r#"{"scheme":"musicbrainz:release","value":"4"}]"#
    );
    assert_eq!(text.unwrap(), stored);
    let with_more = stored.replace(r#""4"}"#, r#""4","since":2}"#);
    tamper(
        library,
        &format!("UPDATE credit_album SET documents_json = '{with_more}'"),
    );
    let album = library.credited(|_| true).unwrap().albums.pop().unwrap();
    assert_eq!(album.choices["discogs"], choice);
}

/// The database takes no row that this server does not write.
#[tokio::test]
async fn credits_that_contradict_themselves_are_refused() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let documents = vec![
        document("2", 1, found("Tin")),
        document("3", 1, Said::Absent),
    ];
    library.store_credit_documents(documents, |_| true).unwrap();
    let choice = Choice {
        documents: vec![release_of("2")],
        linked: None,
        basis: "6".to_owned(),
    };
    library
        .store_credit_choice(&release_of("1"), "discogs", choice, None)
        .unwrap();
    let change = |table: &str, change: &str, row: &str| {
        let change = format!("UPDATE {table} SET {change} WHERE {row}");
        library.run_on_writer_for_test(move |connection| Ok(connection.execute(&change, [])?))
    };
    let (found, absent) = ("value = '2'", "value = '3'");
    let credit_document = |set, row| change("credit_document", set, row);
    assert_eq!(credit_document("reader_version = 2", found).unwrap(), 1);
    for (set, row) in [
        ("reader_version = 0", found),
        ("asked_version = 0", found),
        ("document_zstd = NULL", found),
        ("document_zstd = X''", found),
        ("outcome = 'absent'", found),
        ("document_zstd = X''", absent),
        ("outcome = 'found'", absent),
        ("outcome = 'other'", absent),
    ] {
        assert!(credit_document(set, row).is_err(), "{set}");
    }
    let credit_album = |set| change("credit_album", set, "source = 'discogs'");
    assert_eq!(credit_album("documents_json = '[]'").unwrap(), 1);
    for set in ["documents_json = '['", "documents_json = ''", "basis = ''"] {
        assert!(credit_album(set).is_err(), "{set}");
    }
}

/// Only what can be read takes the place of what could be. That it was asked
/// about is known all the same.
#[tokio::test]
async fn what_was_found_stays_until_something_else_is() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let store = |of: Document| {
        let is_readable = |body: &str| body != UNKNOWN;
        library
            .store_credit_documents(vec![of], is_readable)
            .unwrap();
    };
    let there = || {
        let document = library.credit_document(&subject("2")).unwrap();
        let asked = library
            .credited(|_| true)
            .unwrap()
            .documents
            .remove(&subject("2"));
        (document, asked.map(|asked| asked.version))
    };
    assert_eq!(there(), (None, None));
    // One of no use gives way to any.
    for (reader, said) in [(1, Said::Unreadable), (2, Said::Absent), (3, found("Tin"))] {
        store(document("2", reader, said.clone()));
        assert_eq!(there(), (Some(document("2", reader, said)), Some(reader)));
    }
    for (reader, said) in [(4, Said::Unreadable), (5, Said::Absent)] {
        store(document("2", reader, said));
        let kept = document("2", 3, found("Tin"));
        assert_eq!(there(), (Some(kept), Some(reader)));
    }
    store(document("2", 6, found("Copper")));
    let now = document("2", 6, found("Copper"));
    assert_eq!(there(), (Some(now), Some(6)));
    // What can no longer be read is nothing to keep.
    store(document("2", 7, Said::Found(UNKNOWN.to_owned())));
    store(document("2", 8, Said::Absent));
    let gone = document("2", 8, Said::Absent);
    assert_eq!(there(), (Some(gone), Some(8)));
}

/// In no format that is read.
const UNKNOWN: &str = "{}";

/// Two sources may each say something about one release.
#[tokio::test]
async fn document_is_its_sources_own() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let mut other = document("2", 1, Said::Absent);
    other.of.source = "press".to_owned();
    other.snapshot = Some("2026-12-01".to_owned());
    let all = vec![document("2", 1, found("Tin")), other.clone()];
    library.store_credit_documents(all, |_| true).unwrap();
    assert_eq!(library.credit_document(&other.of).unwrap(), Some(other));
    let said = library
        .credit_document(&subject("2"))
        .unwrap()
        .unwrap()
        .said;
    assert_eq!(said, found("Tin"));
}

/// The snapshot is the one that was asked last, so a source that has given
/// something up is not asked about it for ever.
#[tokio::test]
async fn snapshot_is_the_one_that_was_asked_last() {
    let (rig, _) = attached_match().await;
    let library = &rig.library;
    let mut of = document("2", 1, found("Tin"));
    for (snapshot, said) in [
        ("1", found("Tin")),
        ("2", Said::Absent),
        ("3", Said::Unreadable),
    ] {
        of.snapshot = Some(snapshot.to_owned());
        let asked = Document { said, ..of.clone() };
        library
            .store_credit_documents(vec![asked], |_| true)
            .unwrap();
        // The document stays, of whichever snapshot it was.
        assert_eq!(library.credit_document(&of.of).unwrap(), Some(of.clone()));
    }
}

/// The keys of the services.
const SOURCES: [&str; 2] = ["musicbrainz", "discogs"];

/// How the services word their roles.
fn words() -> Words {
    let files = [
        include_str!("../../../ritornel-musicbrainz/src/words.toml"),
        include_str!("../../../ritornel-discogs/src/words.toml"),
    ];
    Words::read(&files).unwrap()
}

/// A release of this scheme with these titles, on which each of `people`
/// plays, on the tracks of every `step`th place.
fn played_by(scheme: &str, id: usize, titles: &[String], people: usize) -> Document {
    let mut release = releases(&["1"]).releases.remove(0);
    release.edition = ExternalId::new(format!("{scheme}:release"), id.to_string());
    let tracks = titles.iter().map(|title| ritornel_source::Track {
        title: title.clone(),
        length: Some(Duration::from_secs(200)),
        kind: ritornel_source::TrackKind::Ordinary,
        recording: None,
    });
    release.tracks = tracks.collect();
    let classes = [
        "player",
        "writer",
        "producer",
        "recording",
        "mixing",
        "artwork",
    ];
    release.credits = (0..people)
        .map(|person| Credit {
            contributor: Contributor {
                name: format!("Player Number {person}"),
                own_name: None,
                ids: vec![ExternalId::new(
                    format!("{scheme}:artist"),
                    person.to_string(),
                )],
                placeholder: false,
            },
            class: classes[person % classes.len()].to_owned(),
            role: Role {
                name: format!("Role {}", person % 40),
                qualifiers: vec![Qualifier {
                    name: "Lead".to_owned(),
                    credited_as: None,
                    value: None,
                }],
            },
            scope: if person % 3 == 0 {
                Scope::Album
            } else {
                Scope::Tracks((0..titles.len()).step_by(person % 5 + 1).collect())
            },
        })
        .collect();
    let description = ritornel_source::CreditDescription {
        evidence: ritornel_source::Evidence::Editions,
        supplies: &[],
        reader_version: 1,
    };
    let asked = identifier(&release.edition);
    documents(scheme, &description, &asked, Some(&release)).remove(0)
}

/// The credits follow the titles that the tracks have when they are read.
#[test]
fn page_goes_by_the_titles_of_now() {
    let titles = ["Paper Tides", "Low Sun"].map(str::to_owned);
    let counted = Counted {
        release: credits_in(&played_by("musicbrainz", 1, &titles, 2)),
        ..Counted::default()
    };
    let on = |now: [&str; 2]| {
        let merged = counted.merged(&now, &[]);
        let page = merged.page(&now, &words(), &Default::default(), &Default::default());
        let mut sections = page.first.into_iter();
        let writing = sections.find(|section| section.entries[0].name.ends_with('1'));
        writing.map(|section| section.entries[0].tracks.clone())
    };
    // They wrote the first of the two there, wherever that is here.
    assert_eq!(on(["Paper Tides", "Low Sun"]), Some([0].into()));
    assert_eq!(on(["Low Sun", "Paper Tides"]), Some([1].into()));
}

/// An edition counts once by the ID that it has now.
#[tokio::test]
async fn editions_count_once_each() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    let titles = ["Paper Tides".to_owned()];
    let of = |id| played_by("discogs", id, &titles, 1);
    let mut merged = of(2);
    merged.of.id.value = "9".to_owned();
    let editions = [of(1), merged, of(2)];
    let choice = Choice {
        documents: editions.iter().map(|of| of.of.id.clone()).collect(),
        linked: None,
        basis: "1".to_owned(),
    };
    library
        .store_credit_choice(&release_of("1"), "discogs", choice, None)
        .unwrap();
    keep(library, editions.to_vec()).unwrap();
    let album = AlbumRef::Release { id: release.into() };
    let evidence = library
        .credit_evidence(album, true, &SOURCES, links_in)
        .unwrap()
        .unwrap();
    let counted = Counted::of(&evidence.matched.unwrap(), None, |_, _| true).editions;
    let ids: Vec<_> = counted.iter().map(|of| &*of.edition.value).collect();
    assert_eq!(ids, ["1", "2"]);
    // What a source said that is not known any more is there all the same.
    let evidence = library.credit_evidence(album, true, &["musicbrainz"], links_in);
    let matched = evidence.unwrap().unwrap().matched.unwrap();
    assert_eq!(matched.sources, ["musicbrainz", "discogs"]);
    let counted = Counted::of(&matched, None, |_, _| false).editions;
    assert_eq!(counted.len(), 2);
}

/// By the order that is given, and not by their names.
#[tokio::test]
async fn first_source_of_a_release_decides() {
    let (rig, release) = attached_match().await;
    let of = |source, title: &str| {
        let mut document = played_by(source, 1, &[title.to_owned()], 1);
        document.of.id = release_of("1");
        document
    };
    let both = ["atlas", "musicbrainz"].map(|source| of(source, source));
    keep(&rig.library, both.to_vec()).unwrap();
    let album = AlbumRef::Release { id: release.into() };
    for (order, first) in [
        (&["musicbrainz", "atlas"][..], "musicbrainz"),
        (&["atlas", "musicbrainz"], "atlas"),
        // One that is no longer known comes after those that are.
        (&["musicbrainz"], "musicbrainz"),
        (&[], "atlas"),
    ] {
        let evidence = rig.library.credit_evidence(album, true, order, links_in);
        let matched = evidence.unwrap().unwrap().matched.unwrap();
        let counted = Counted::of(&matched, None, |_, _| true).release.unwrap();
        assert_eq!(counted.tracks[0].title, first, "{order:?}");
    }
}

/// Prints what reading a page costs, for an album of 20 tracks with eight
/// editions of 150 credits each, and for one with far more than any has. Run it
/// with
///
/// ```text
/// cargo test --release -p ritornel-engine album_credits_cost -- --ignored --nocapture
/// ```
#[tokio::test]
#[ignore = "measures; run it by name with --ignored"]
#[allow(clippy::print_stderr)]
async fn album_credits_cost() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    let (words, policy) = (words(), attaching(""));
    let titles: Vec<String> = (0..20).map(|at| format!("Paper Tides Nr {at}")).collect();
    for (what, people, printed) in [("many", 300, 150), ("too many", 6_000, 6_000)] {
        let mut documents = vec![played_by("musicbrainz", 1, &titles, people)];
        let editions = (1..=8).map(|id| played_by("discogs", id, &titles, printed));
        documents.extend(editions);
        let choice = Choice {
            documents: documents[1..].iter().map(|of| of.of.id.clone()).collect(),
            linked: None,
            basis: "1".to_owned(),
        };
        keep(library, documents).unwrap();
        library
            .store_credit_choice(&release_of("1"), "discogs", choice, None)
            .unwrap();
        for _ in 0..3 {
            let began = Instant::now();
            let album = AlbumRef::Release { id: release.into() };
            let evidence = library
                .credit_evidence(album, true, &SOURCES, links_in)
                .unwrap()
                .unwrap();
            let read = began.elapsed();
            let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
            let began = Instant::now();
            let matched = evidence.matched.unwrap();
            let counted = Counted::of(&matched, Some(&policy), |_, _| true);
            let merged = counted.merged(&titles, &[]);
            let page = merged.page(&titles, &words, &Default::default(), &Default::default());
            let mut answer = AlbumCredits {
                release_id: release.into(),
                identification: evidence.identification,
                providers: Vec::new(),
                track_ids: Vec::new(),
                lead: Vec::new(),
                sections: Vec::new(),
                more_entries: 0,
                details: None,
                portrait_sources: Vec::new(),
                library_revision: evidence.library_revision,
            };
            let tracks = evidence.tracks.iter().map(|(id, _)| (*id).into());
            fill(&mut answer, tracks.collect(), page, &Default::default()).unwrap();
            let made = began.elapsed();
            let entries: usize = answer.sections.iter().map(|of| of.entries.len()).sum();
            let more = answer.more_entries;
            let bytes = serde_json::to_vec(&answer).unwrap().len();
            assert!(bytes <= MAX_CREDITS_BYTES);
            eprintln!(
                "{what}: read in {read:?}, made in {made:?}: {entries} entries and {more} more, \
                 {bytes} bytes"
            );
        }
    }
}

/// Prints what it costs to look up everybody of a page in a library of 1,000 albums with
/// nine documents each: after a start, again, and after something was written. Run it with
///
/// ```text
/// cargo test --release -p ritornel-engine library_signals_cost -- --ignored --nocapture
/// ```
#[tokio::test]
#[ignore = "measures; run it by name with --ignored"]
#[allow(clippy::print_stderr)]
async fn library_signals_cost() {
    const ALBUMS: usize = 1_000;
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    let titles: Vec<String> = (0..12).map(|at| format!("Paper Tides Nr {at}")).collect();
    // All say the same, and are stored in one write: only reading them is measured.
    let recorded = played_by("musicbrainz", 1, &titles, 150);
    let printed = played_by("discogs", 1, &titles, 80);
    let about = |of: &Document, id: usize| {
        let mut of = of.clone();
        of.of.id.value = id.to_string();
        of
    };
    let (mut documents, mut rows) = (Vec::new(), String::new());
    for album in 0..ALBUMS {
        let to = 1_000_000 + album;
        let editions = (1..=8).map(|nth| 10 * to + nth);
        documents.push(about(&recorded, to));
        documents.extend(editions.map(|id| about(&printed, id)));
        let chosen: Vec<_> = documents[documents.len() - 8..]
            .iter()
            .map(|of| &of.of.id)
            .collect();
        let chosen = serde_json::to_string(&chosen).unwrap();
        for (id, kind) in [(to, "release_group"), (2 * to, "release")] {
            rows += &format!("INSERT INTO entity VALUES ({id}, '{kind}', randomblob(16), 1);");
        }
        rows += &format!(
            "INSERT INTO release_group (id, public_uuid, rev)
             SELECT id, public_uuid, 1 FROM entity WHERE id = {to};
             INSERT INTO release (id, public_uuid, release_group_id, tile_key, listed, rev)
             SELECT id, public_uuid, {to}, {to}, 1, 1 FROM entity WHERE id = 2 * {to};
             INSERT INTO release_identification
               (release_id, outcome, step, edition_scheme, edition_value, basis_json,
                identifying_hash, describing_hash, policy_version, reader_version,
                decided_at_ms, rev)
             VALUES (2 * {to}, 'attached', 'tag', 'musicbrainz:release', '{to}', '{{}}',
                randomblob(32), randomblob(32), '1', '1', 1, 1);
             INSERT INTO credit_album
             VALUES ('musicbrainz:release', '{to}', 'discogs', '{chosen}', '1', 1);"
        );
    }
    keep(library, documents).unwrap();
    tamper(library, &rows);
    let person = |number| BTreeSet::from([crate::artwork::PersonId::Discogs(number)]);
    let people: Vec<_> = (1..=300).map(person).collect();
    for what in ["after a start", "again", "after a write"] {
        if what == "after a write" {
            tamper(library, "UPDATE release SET plays = 1 WHERE id = 2000000");
        }
        let began = Instant::now();
        let signals = library
            .credits_snapshot(|at| at.signals(release, &people))
            .unwrap();
        let took = began.elapsed();
        assert_eq!(signals[0].credited_albums as usize, ALBUMS);
        eprintln!("{what}: {took:?}");
    }
}
