//! Which albums credits are wanted of, and what is stored for them.

use ritornel_catalog::credit_store::{Choice, Credited, Document, Said, Subject};

use super::by_hand::{attached_match, choose, matched, open, refuse, undo};
use super::*;
use crate::LibraryStore;
use crate::invent::testing::tamper;

fn release_of(value: &str) -> Identifier {
    Identifier {
        scheme: "musicbrainz:release".to_owned(),
        value: value.to_owned(),
    }
}

/// The releases that albums are matched to.
fn wanted(library: &LibraryStore) -> Vec<String> {
    let Credited { albums, .. } = library.credited().unwrap();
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
    let albums = rig.library.credited().unwrap().albums;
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
    let read = || library.credited().unwrap().albums.pop().unwrap().choices;
    assert!(read().is_empty());
    let store = |source: &str, documents: &[&str], basis: &str| {
        let choice = Choice {
            documents: documents.iter().copied().map(release_of).collect(),
            linked: None,
            basis: basis.to_owned(),
        };
        let stored =
            library.store_credit_choice(release_of("1"), source.to_owned(), choice.clone());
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
    let stored = library.store_credit_choice(release_of("1"), "press".to_owned(), choice.clone());
    stored.unwrap();
    assert_eq!(read(), [second, ("press".to_owned(), choice)].into());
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
        .store_credit_choice(to, "discogs".to_owned(), choice.clone())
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
    let album = library.credited().unwrap().albums.pop().unwrap();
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
        .store_credit_choice(release_of("1"), "discogs".to_owned(), choice)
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
        let asked = library.credited().unwrap().documents.remove(&subject("2"));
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
