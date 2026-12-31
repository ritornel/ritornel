//! Portraits of the people that an album credits: whom one is looked for, and that
//! nobody is asked before the credits are read.

use ritornel_engine::artwork::PersonId;

use super::*;
use crate::session::SessionGrant;

/// Somebody that MusicBrainz credits.
const WREN: &str = "0000000b-0000-4000-8000-000000000000";
const BRAM: &str = "0000000c-0000-4000-8000-000000000000";

const WITHOUT_MUSICBRAINZ: Lookups = Lookups {
    musicbrainz: false,
    ..ON
};

/// A credit: the role, the ID and the name.
type Said<'a> = (&'a str, &'a str, &'a str);

impl Fakes {
    /// Has MusicBrainz credit these for the first song of the album number `n`, and
    /// Discogs those on its edition.
    fn credits(&self, n: u32, recorded: &[Said<'_>], printed: &[Said<'_>]) {
        // Keep background album-artist requests out of the counts for people.
        let nobody = "125ec42a-7229-4250-afc5-e057484327fe";
        self.credits_by((nobody, "Fern Depot"), n, recorded, printed);
    }

    /// The same of an album by the artist with this ID and name.
    fn credits_by(
        &self,
        (id, name): (&str, &str),
        n: u32,
        recorded: &[Said<'_>],
        printed: &[Said<'_>],
    ) {
        let first = edition(n.into(), 1);
        let mut release = described(n, &[format!("release/{first}")]);
        release["artist-credit"] = json!([{"name": name, "artist": {"id": id, "name": name}}]);
        release["release-group"]["artist-credit"] = release["artist-credit"].clone();
        let by = |(kind, id, name): &Said<'_>| {
            json!({"type": kind, "target-type": "artist", "direction": "backward",
                "attributes": [], "attribute-credits": {}, "attribute-values": {},
                "target-credit": "", "artist": {"id": id, "name": name, "sort-name": name}})
        };
        release["media"][0]["tracks"][0]["recording"]["relations"] =
            recorded.iter().map(by).collect();
        self.musicbrainz.release(&release_id(n), &release);
        let mut release: Value = serde_json::from_str(&super::super::printed(n, first, 3)).unwrap();
        release.as_object_mut().unwrap().remove("master_id");
        let by = |(role, id, name): &Said<'_>| {
            let id: u64 = id.parse().unwrap();
            json!({"id": id, "name": name, "anv": "", "role": role, "tracks": ""})
        };
        release["extraartists"] = printed.iter().map(by).collect();
        self.discogs.release(first, &release.to_string());
    }

    /// Has MusicBrainz say that this is a group with these members, each since a year where
    /// it knows one.
    fn has_members(&self, band: &str, members: &[(&str, Option<&str>)]) {
        let member = |(id, begin): &(&str, Option<&str>)| {
            json!({"type": "member of band", "target-type": "artist", "direction": "backward",
                "begin": begin, "end": null, "ended": false, "attributes": [],
                "artist": {"id": id, "name": "A Member"}})
        };
        let relations: Vec<_> = members.iter().map(member).collect();
        let band_said = json!({"id": band, "type": "Group", "relations": relations});
        self.musicbrainz.reply(band, 200, &band_said.to_string());
    }

    /// Has Wikimedia Commons answer `P31` (instance of) for `entity` with this class Q-ID.
    fn wikidata_kind(&self, entity: &str, class_id: &str) {
        let reply = json!({
            "claims": {
                "P31": [{
                    "rank": "normal",
                    "mainsnak": {
                        "snaktype": "value",
                        "datavalue": {"value": {"entity-type": "item", "id": class_id}},
                    },
                }],
            },
        });
        self.wikimedia.reply(
            format!("claims:P31:{entity}"),
            200,
            &JSON,
            reply.to_string(),
        );
    }

    /// Has Discogs give these pictures for the artist with this number, with the first
    /// marked `primary` and the rest `secondary`.
    fn has_at_discogs(&self, id: u64, pictures: &[Vec<u8>]) {
        let images = pictures.iter().enumerate().map(|(at, picture)| {
            let file = format!("pictures/{id}-{at}.png");
            self.discogs.file(&file, 200, picture);
            let uri = format!("{}{file}", self.discogs.base_url());
            let kind = if at == 0 { "primary" } else { "secondary" };
            json!({"type": kind, "uri": uri, "width": 1500, "height": 900})
        });
        let artist = json!({"id": id, "images": images.collect::<Vec<_>>()});
        self.discogs.artist(id, 200, &artist.to_string());
    }

    /// What was asked about people, and which pictures of them: the paths at Discogs, and
    /// how often the others were asked.
    fn asked_about_people(&self) -> (Vec<String>, [usize; 3]) {
        let at_discogs = self.discogs.seen().into_iter().map(|seen| seen.path);
        let of_people = |path: &String| path.contains("/artists/") || path.contains("pictures/");
        let [musicbrainz, _, theaudiodb, wikimedia, _] = self.asked_about_artists();
        (
            at_discogs.filter(of_people).collect(),
            [musicbrainz, wikimedia, theaudiodb],
        )
    }
}

impl Rig {
    /// `albums.credits` of the album number `n`, as a client reads it.
    fn credits(&self, n: u32) -> Value {
        self.call("albums.credits", json!({"ref": self.tile(n)["ref"]}))
    }

    /// The same, once a client has it open and nothing more is to be done about it.
    async fn read_through(&self, n: u32) -> Value {
        self.focus(n);
        self.settled().await;
        self.credits(n)
    }

    /// How often a portrait of somebody credited shows.
    fn shown(&self) -> usize {
        self.sizes("person_portrait").len()
    }
}

/// Whoever is credited, in order, with whether they have a portrait.
fn credited(credits: &Value) -> Vec<(&str, bool)> {
    let sections = credits["sections"].as_array().unwrap().iter();
    let entries = sections.flat_map(|of| of["entries"].as_array().unwrap());
    entries
        .map(|of| (of["name"].as_str().unwrap(), of.get("imageId").is_some()))
        .collect()
}

fn sources(credits: &Value) -> Vec<&str> {
    let sources = credits["portraitSources"].as_array();
    let sources = sources.into_iter().flatten();
    sources.map(|of| of["source"].as_str().unwrap()).collect()
}

/// The first album with one credit from MusicBrainz, whom it says is of this kind.
async fn produced_by(fakes: Fakes) -> Rig {
    fakes.credits(1, &[("producer", WREN, "Wren Calloway")], &[]);
    let rig = Rig::started(1, fakes);
    rig.settled().await;
    rig
}

#[tokio::test]
async fn only_people_of_an_album_in_focus_are_looked_for() {
    let fakes = Fakes::start();
    let printed = [("Photography By", "72", "Ada Quill")];
    fakes.credits(1, &[("producer", WREN, "Wren Calloway")], &printed);
    let printed = [("Photography By", "73", "Tom Reed")];
    fakes.credits(2, &[("producer", BRAM, "Bram Holt")], &printed);
    fakes.knows(WREN, json!("Person"), Some("Q42"), None);
    fakes.knows(BRAM, json!("Person"), Some("Q43"), None);
    fakes.has_commons((1500, 900), &face());
    fakes.has_at_discogs(72, &[face()]);
    fakes.has_at_discogs(73, &[face()]);
    let mut rig = Rig::started(2, fakes);
    rig.settled().await;
    // Both are matched and have their credits, and their pages were read.
    for n in [1, 2] {
        rig.call("albums.get", json!({"ref": rig.tile(n)["ref"]}));
        rig.credits(n);
    }
    rig.settled().await;
    assert_eq!(rig.fakes.asked_about_people(), (vec![], [0; 3]));

    let before = rig.credits(1);
    assert_eq!(
        credited(&before),
        [("Wren Calloway", false), ("Ada Quill", false)]
    );
    assert!(before.get("portraitSources").is_none(), "{before}");
    let after = rig.read_through(1).await;
    assert_eq!(
        credited(&after),
        [("Wren Calloway", true), ("Ada Quill", true)]
    );
    let asked = ["/artists/72", "/pictures/72-0.png"].map(str::to_owned);
    let (at_discogs, others) = rig.fakes.asked_about_people();
    assert_eq!(at_discogs, asked);
    // The P18 claims, P31 kind check, file info, and picture download.
    assert_eq!(others, [1, 4, 0]);
    let about = |id: &str| {
        let seen = rig.fakes.musicbrainz.seen();
        seen.iter().any(|seen| seen.path.contains(id))
    };
    assert!(about(WREN) && !about(BRAM));

    // Nothing more is asked when it is read again, nor after a restart.
    rig.read_through(1).await;
    rig.reopen(ON, "").await;
    rig.start();
    rig.settled().await;
    assert_eq!(credited(&rig.credits(1)), credited(&after));
    rig.settled().await;
    assert_eq!(rig.fakes.asked_about_people(), (at_discogs, others));
    rig.stop().await;
}

/// Each client has a session of its own. What only the one that goes had on screen is let go
/// of before anything more is sent for it, and what the other has goes on.
#[tokio::test]
async fn portraits_end_with_the_last_focus_on_their_album() {
    let fakes = Fakes::start();
    fakes.credits(1, &[("producer", WREN, "Wren Calloway")], &[]);
    fakes.credits(2, &[("producer", BRAM, "Bram Holt")], &[]);
    fakes.knows(WREN, json!("Person"), Some("Q42"), None);
    fakes.knows(BRAM, json!("Person"), Some("Q43"), None);
    fakes.has_commons((1500, 900), &face());
    let mut rig = Rig::started(2, fakes);
    rig.settled().await;
    let held = rig.fakes.wikimedia.hold("claims");
    rig.focus(1);
    let about = |id: &str| {
        let seen = rig.fakes.musicbrainz.seen();
        seen.iter().any(|seen| seen.path.contains(id))
    };
    until("asked about her", || !rig.fakes.wikimedia.seen().is_empty()).await;
    let other = rig.core.open_session(SessionGrant::OWNER).unwrap();
    other.greet();
    let subject = json!({"subject": {"type": "album", "id": rig.tile(2)["ref"]["id"]}});
    let request = Frame::Request(Request {
        id: RequestId::Number(1),
        method: "focus".to_owned(),
        params: Some(subject),
    });
    rig.core.dispatch(&other, request).unwrap();
    // Closing it ends its focus as saying so does.
    let mut woken = rig.core.reconciler().woken();
    woken.borrow_and_update();
    rig.core.close_session(&rig.session);
    assert!(woken.has_changed().unwrap());
    drop(held);
    until("found his", || rig.shown() == 1).await;
    idle(&rig.core).await;
    assert!(about(BRAM));
    // Her P18 came, and neither P31 nor Commons was asked for her; Bram ran all 4.
    assert!(about(WREN));
    assert_eq!(rig.fakes.wikimedia.seen().len(), 1 + 4);
    rig.core.close_session(&other);
    rig.stop().await;
}

#[tokio::test]
async fn company_is_asked_about_nowhere() {
    let fakes = Fakes::start();
    let printed = [
        ("Recorded At", "81", "Fern Rooms"),
        ("Mastered At", "81", "Fern Rooms"),
        ("Pressed By", "82", "Low Tide Discs"),
        ("Photography By", "194", "Various"),
    ];
    fakes.credits(1, &[], &printed);
    for id in [81, 82, 194] {
        fakes.has_at_discogs(id, &[face()]);
    }
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    let credited = credited(&credits);
    assert!(credited.contains(&("Fern Rooms", false)), "{credited:?}");
    assert!(credited.contains(&("Low Tide Discs", false)));
    assert!(credited.iter().all(|(_, has_portrait)| !has_portrait));
    assert_eq!(rig.fakes.asked_about_people(), (vec![], [0; 3]));
    rig.stop().await;
}

/// Each is credited at Discogs with one role, and has a picture with a face there.
#[tokio::test]
async fn role_decides_who_is_looked_for() {
    let companies = [
        "Management Company",
        "Marketing Company",
        "Production Company",
        "Rights Society",
        "Distribution",
        "Recorded At (Studio)",
    ];
    let people = [
        "Executive Producer",
        "Label Manager",
        "Art Direction By",
        "Tour Manager",
        "Road Manager",
        "Producer",
        "Engineer",
    ];
    let fakes = Fakes::start();
    let roles = companies.iter().chain(&people);
    let ids: Vec<String> = (101..114).map(|id: u64| id.to_string()).collect();
    let names: Vec<String> = roles.clone().map(|role| format!("The {role}")).collect();
    let printed = roles.zip(ids.iter().zip(&names));
    let printed: Vec<Said<'_>> = printed
        .map(|(role, (id, name))| (*role, id.as_str(), name.as_str()))
        .collect();
    fakes.credits(1, &[], &printed);
    for id in 101..114 {
        fakes.has_at_discogs(id, &[face()]);
    }
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    let credited: BTreeMap<_, _> = credited(&credits).into_iter().collect();
    let expected = names.iter().enumerate();
    let expected = expected.map(|(at, name)| (name.as_str(), at >= companies.len()));
    assert_eq!(credited, expected.collect());
    let (asked, _) = rig.fakes.asked_about_people();
    let is_company = |id: u64| {
        let about = [format!("/artists/{id}"), format!("/pictures/{id}-")];
        asked
            .iter()
            .any(|path| about.iter().any(|of| path.starts_with(of)))
    };
    assert!(!(101..107).any(is_company), "{asked:?}");
    rig.stop().await;
}

/// Only Discogs knows them, so nothing says that they are anybody but a face.
/// A creative role falls through from a faceless primary image to a secondary with a face.
#[tokio::test]
async fn portrait_from_discogs_alone_needs_a_face() {
    let fakes = Fakes::start();
    let printed = [("Drums", "72", "Ada Quill"), ("Design", "73", "Tom Reed")];
    fakes.credits(1, &[], &printed);
    fakes.has_at_discogs(72, &[square(900, RED), face()]);
    fakes.has_at_discogs(73, &[square(900, RED)]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    assert_eq!(
        credited(&credits),
        [("Ada Quill", true), ("Tom Reed", false)]
    );
    let source = json!([{"source": "discogs", "credit": "Data provided by Discogs",
        "creditUrl": "https://www.discogs.com/artist/72"}]);
    assert_eq!(credits["portraitSources"], source);
    let statuses = "SELECT status FROM artwork_offer WHERE subject_kind = 'person_portrait'
                    ORDER BY subject_key, source_order";
    assert_eq!(rig.rows(statuses), ["dropped", "stored", "dropped"]);
    let subjects = "SELECT subject_key FROM artwork_display";
    assert_eq!(rig.rows(subjects), ["discogs:artist:72"]);
    // It is cut around the face, and served as any picture is.
    let entry = &credits["sections"][0]["entries"][0];
    let art: ritornel_contract::ImageId = serde_json::from_value(entry["imageId"].clone()).unwrap();
    let portrait = rig.served(art.into(), 64).await.unwrap();
    assert_eq!(portrait.dimensions(), (64, 64));
    assert!(!is_near(Some(portrait.get_pixel(32, 32).0), PLAIN));
    // Whoever has none is not asked about again before a month is over.
    let asked = rig.fakes.asked_about_people();
    rig.read_through(1).await;
    assert_eq!(rig.fakes.asked_about_people(), asked);
    rig.stop().await;
}

#[tokio::test]
async fn commons_comes_first_and_theaudiodb_is_not_asked() {
    let commons = "https://commons.example/File:Wren.png";
    let discogs = "https://www.discogs.com/artist/72";
    // Wikimedia comes first, Discogs second; TheAudioDB is disabled for credited people.
    for (who, asked, page, shows) in [
        ("wikimedia", [4, 0, 0], Some(commons), true),
        ("discogs", [1, 2, 0], Some(discogs), true),
        ("theaudiodb", [1, 1, 0], None, false),
    ] {
        let fakes = Fakes::start();
        fakes.knows(WREN, json!("Person"), Some("Q42"), Some(72));
        let picture = face();
        match who {
            "wikimedia" => fakes.has_commons((300, 300), &picture),
            "discogs" => fakes.has_at_discogs(72, &[picture]),
            _ => fakes.has_audiodb(&picture),
        }
        let mut rig = produced_by(fakes).await;
        let credits = rig.read_through(1).await;
        assert_eq!(credited(&credits), [("Wren Calloway", shows)], "{who}");
        let named: Vec<_> = page.map(|_| who).into_iter().collect();
        assert_eq!(sources(&credits), named);
        if let Some(page) = page {
            let source = &credits["portraitSources"][0];
            assert_eq!(source["creditUrl"].as_str(), Some(page));
            assert!(source["credit"].is_string(), "{who}");
        }
        let (at_discogs, [musicbrainz, wikimedia, theaudiodb]) = rig.fakes.asked_about_people();
        assert_eq!([wikimedia, at_discogs.len(), theaudiodb], asked, "{who}");
        assert_eq!(musicbrainz, 1);
        // Fanart.tv and TheAudioDB are asked about library artists alone.
        assert_eq!(rig.fakes.fanarttv.seen().len(), 0);
        assert_eq!(rig.fakes.theaudiodb.seen().len(), 0);
        rig.stop().await;
    }
}

#[tokio::test]
async fn failure_is_waited_for() {
    let fakes = Fakes::start();
    fakes.knows(WREN, json!("Person"), Some("Q42"), Some(72));
    fakes.wikimedia.reply("claims".to_owned(), 503, &JSON, "{}");
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = produced_by(fakes).await;
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", false)]);
    assert_eq!(rig.fakes.asked_about_people().0, [""; 0]);
    // The album is not read again, and it is tried again all the same.
    rig.fakes.has_commons((1500, 900), &face());
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("shown", || rig.shown() == 1).await;
    assert_eq!(sources(&rig.credits(1)), ["wikimedia"]);
    rig.stop().await;
}

/// Their names have nothing in common, and MusicBrainz links the one to the other.
#[tokio::test]
async fn verified_link_makes_one_entry_of_two() {
    let fakes = Fakes::start();
    let printed = [("Drums", "72", "Tom Reed")];
    fakes.credits(1, &[("performer", WREN, "Wren Calloway")], &printed);
    fakes.knows(WREN, json!("Person"), None, Some(72));
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    // Nothing has asked about them yet.
    let names = |credits: &Value| -> Vec<String> {
        let credited = credited(credits).into_iter();
        credited.map(|(name, _)| name.to_owned()).collect()
    };
    assert_eq!(names(&rig.credits(1)), ["Tom Reed", "Wren Calloway"]);
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", true)]);
    let roles = &credits["sections"][0]["entries"][0]["roles"];
    assert_eq!(roles[0]["text"], "Drums", "{roles}");
    rig.stop().await;
}

#[tokio::test]
async fn kind_of_subject_decides() {
    // What MusicBrainz says that they are, whether the picture has a face, and whether
    // it shows.
    for (kind, has_face, shows) in [
        (json!("Person"), false, false),
        (json!("Person"), true, true),
        (json!("Group"), false, true),
        (json!(null), false, false),
        (json!(null), true, true),
        (json!("Character"), true, false),
    ] {
        let fakes = Fakes::start();
        fakes.knows(WREN, kind.clone(), Some("Q42"), None);
        let picture = if has_face { face() } else { square(900, RED) };
        fakes.has_commons((900, 900), &picture);
        let mut rig = produced_by(fakes).await;
        let credits = rig.read_through(1).await;
        assert_eq!(credited(&credits), [("Wren Calloway", shows)], "{kind}");
        let is_asked = !rig.fakes.wikimedia.seen().is_empty();
        assert_eq!(is_asked, kind != "Character", "{kind}");
        rig.stop().await;
    }
}

/// With MusicBrainz off nobody says what they are.
#[tokio::test]
async fn face_is_needed_with_musicbrainz_off() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Drums", "72", "Wren Calloway")]);
    fakes.has_at_discogs(72, &[square(300, RED)]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    rig.reopen(WITHOUT_MUSICBRAINZ, "").await;
    rig.start();
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", false)]);
    let (at_discogs, others) = rig.fakes.asked_about_people();
    assert_eq!(at_discogs, ["/artists/72", "/pictures/72-0.png"]);
    assert_eq!(others, [0, 0, 0]);
    rig.stop().await;
}

/// What MusicBrainz said before it was switched off is no word for a picture that comes
/// after that.
#[tokio::test]
async fn stored_kind_is_no_face_with_musicbrainz_off() {
    let fakes = Fakes::start();
    fakes.knows(WREN, json!("Person"), None, Some(72));
    fakes.discogs.artist(72, 503, "{}");
    let mut rig = produced_by(fakes).await;
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", false)]);
    assert_eq!(rig.fakes.asked_about_people().1[0], 1);
    rig.fakes.has_at_discogs(72, &[square(300, RED)]);
    rig.reopen(WITHOUT_MUSICBRAINZ, "").await;
    rig.start();
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", false)]);
    let statuses = "SELECT status FROM artwork_offer WHERE subject_kind = 'person_portrait'";
    assert_eq!(rig.rows(statuses), ["dropped"]);
    rig.stop().await;
}

/// The first album, whose producer got a portrait while their MusicBrainz kind was unknown.
async fn with_portrait_of_unknown_kind() -> Rig {
    let fakes = Fakes::start();
    fakes.knows(WREN, json!(null), Some("Q42"), None);
    fakes.has_commons((1500, 900), &face());
    let rig = produced_by(fakes).await;
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", true)]);
    rig
}

/// A server before this one stored the lines as a wiki has them.
#[tokio::test]
async fn stored_commons_credit_is_cleaned() {
    let mut rig = with_portrait_of_unknown_kind().await;
    rig.has_old_commons_credits();
    let credits = rig.credits(1);
    let entry = &credits["sections"][0]["entries"][0]["portraitSource"];
    for source in [&credits["portraitSources"][0], entry] {
        assert_eq!(source["credit"], CLEANED);
    }
    rig.stop().await;
}

/// The library gets an artist with the same ID, of whom MusicBrainz is asked.
#[tokio::test]
async fn portrait_goes_once_an_artist_is_known_to_be_nobody() {
    let mut rig = with_portrait_of_unknown_kind().await;
    rig.fakes.knows(WREN, json!("Character"), None, None);
    // Clear the earlier unknown-kind links so adding the library artist triggers a fresh lookup.
    rig.core
        .with_library(|_, library| {
            library.write(
                ritornel_engine::WriteRequest {
                    method: "test.clear_links",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_engine::WriteScope::NonCatalog,
                    ritornel_engine::InvalidationSet::NONE,
                ),
                |write| {
                    write.connection().execute(
                        "DELETE FROM credit_document WHERE scheme = 'musicbrainz:artist'",
                        [],
                    )?;
                    Ok(String::new())
                },
            )?;
            Ok::<_, Error>(())
        })
        .unwrap()
        .unwrap();
    assert_eq!(rig.shown(), 1);
    let music = rig.scratch.path().join("music");
    write_by(&music, "Low Tide", "Wren Calloway", Some(WREN));
    rig.rescan();
    until("hidden", || rig.shown() == 0).await;
    rig.settled().await;
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", false)]);
    assert!(credits.get("portraitSources").is_none(), "{credits}");
    assert_eq!(rig.shown(), 0);
    rig.stop().await;
}

/// A row that was left behind is not shown, and goes once the credits are read.
#[tokio::test]
async fn portrait_that_is_left_of_nobody_is_not_shown() {
    use ritornel_engine::credit_sources::{Document, Said};
    let mut rig = with_portrait_of_unknown_kind().await;
    let document = Document {
        of: Subject {
            source: "musicbrainz".to_owned(),
            id: Identifier {
                scheme: "musicbrainz:artist".to_owned(),
                value: WREN.to_owned(),
            },
        },
        snapshot: None,
        version: 1,
        said: Said::Found(r#"{"format":1,"kind":"other"}"#.to_owned()),
    };
    let stored = rig
        .core
        .with_library(|_, library| library.store_credit_documents(vec![document], |_| true));
    stored.unwrap().unwrap();
    assert_eq!(rig.shown(), 1);
    assert_eq!(credited(&rig.credits(1)), [("Wren Calloway", false)]);
    rig.wake();
    until("hidden", || rig.shown() == 0).await;
    rig.stop().await;
}

#[tokio::test]
async fn crop_is_around_one_face_and_in_the_middle_of_several() {
    let band = drawn(1500, 900, &[(400.0, 450.0), (1100.0, 450.0)]);
    for (picture, is_middle) in [(face(), false), (band, true)] {
        let kind = if is_middle { "Group" } else { "Person" };
        let fakes = Fakes::start();
        fakes.knows(WREN, json!(kind), Some("Q42"), None);
        fakes.has_commons((1500, 900), &picture);
        let mut rig = produced_by(fakes).await;
        rig.read_through(1).await;
        let size = rig.sizes("person_portrait").remove(0);
        let (width, height) = size.split_once(" x ").unwrap();
        assert_eq!(width, height);
        assert_eq!(size == "900 x 900", is_middle, "{size}");
        rig.stop().await;
    }
}

/// Two services have them by one name, which is no proof that they are one person. The
/// picture is kept for every album, so what Discogs has is not taken for theirs unless
/// MusicBrainz links to it.
#[tokio::test]
async fn pair_by_name_is_not_followed_to_the_other_service() {
    let fakes = Fakes::start();
    let recorded = [("producer", WREN, "Wren Calloway")];
    let printed = [("Photography By", "72", "Wren Calloway")];
    fakes.credits(1, &recorded, &printed);
    fakes.knows(WREN, json!("Person"), None, None);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    assert!(credited(&credits).iter().all(|(_, shows)| !shows));
    let (at_discogs, others) = rig.fakes.asked_about_people();
    assert_eq!((at_discogs.len(), others), (0, [1, 0, 0]));
    rig.stop().await;
}

/// The ID that MusicBrainz has for them cannot be used. The one at Discogs is still only
/// theirs by name.
#[tokio::test]
async fn malformed_id_does_not_give_way_to_one_joined_by_name() {
    let fakes = Fakes::start();
    let recorded = [("producer", "no ID", "Ada Quill")];
    fakes.credits(1, &recorded, &[("Photography By", "72", "Ada Quill")]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    let nobody = [("Ada Quill", false), ("Ada Quill", false)];
    assert_eq!(credited(&credits), nobody);
    assert_eq!(rig.fakes.asked_about_people(), (vec![], [0; 3]));
    rig.stop().await;
}

/// Each of two clients has an album open, and one of them goes.
#[tokio::test]
async fn session_that_closes_takes_its_album_out_of_focus() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Photography By", "72", "Ada Quill")]);
    fakes.credits(2, &[], &[("Photography By", "73", "Tom Reed")]);
    for id in [72, 73] {
        fakes.has_at_discogs(id, &[face()]);
    }
    let mut rig = Rig::started(2, fakes);
    rig.settled().await;
    rig.reopen(ON, "").await;
    rig.start_worker();
    let grant = crate::session::SessionGrant::OWNER;
    let other = rig.core.open_session(grant).unwrap();
    other.greet();
    rig.focus(1);
    let own = std::mem::replace(&mut rig.session, Arc::clone(&other));
    rig.focus(2);
    rig.session = own;
    rig.core.close_session(&other);
    rig.start_lookups();
    rig.settled().await;
    let (asked, _) = rig.fakes.asked_about_people();
    assert_eq!(asked, ["/artists/72", "/pictures/72-0.png"]);
    rig.stop().await;
}

#[tokio::test]
async fn sources_are_named_once_and_in_order() {
    let fakes = Fakes::start();
    let recorded = [
        ("producer", WREN, "Wren Calloway"),
        ("mix", BRAM, "Bram Holt"),
    ];
    let printed = [("Photography By, Design", "72", "Ada Quill")];
    fakes.credits(1, &recorded, &printed);
    for id in [WREN, BRAM] {
        fakes.knows(id, json!("Person"), Some("Q42"), None);
    }
    fakes.has_commons((1500, 900), &face());
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits).len(), 3);
    let commons = &credits["portraitSources"][0];
    assert_eq!(sources(&credits), ["wikimedia", "discogs"]);
    assert!(commons["credit"].as_str().unwrap().contains("CC BY 4.0"));
    let link = "https://commons.example/File:Wren.png";
    assert_eq!(commons["creditUrl"], link);
    rig.stop().await;
}

/// It is told as `credits`, not `artwork`, so clients refresh only open album credits,
/// no player is told again what plays, and no device is woken (`Fanout::changed`).
#[tokio::test]
async fn portrait_that_lands_is_told_of_as_credits() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Photography By", "72", "Ada Quill")]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let mark = |rig: &Rig| {
        let mark = |library: &LibraryStore| library.identification_mark().unwrap();
        rig.core.with_library(|_, library| mark(library)).unwrap()
    };
    let before = mark(&rig);
    // Whatever was to be told before.
    rig.pass_time(Duration::from_secs(60)).await;
    rig.told();
    let shown = rig.core.artwork().shown.subscribe();
    rig.read_through(1).await;
    assert_eq!(rig.told(), [LibraryChange::Credits]);
    assert!(!shown.has_changed().unwrap());
    assert_eq!(mark(&rig), before);
    rig.stop().await;
}

/// Hiding a credited person's portrait through `hide_person` when MusicBrainz
/// classifies them as not a person emits `credits`.
#[tokio::test]
async fn hiding_person_portrait_emits_credits() {
    use ritornel_engine::credit_sources::{Document, Said};

    let mut rig = with_portrait_of_unknown_kind().await;
    rig.told();
    let wren: Id = WREN.parse().unwrap();
    let document = Document {
        of: Subject {
            source: "musicbrainz".to_owned(),
            id: Identifier {
                scheme: "musicbrainz:artist".to_owned(),
                value: WREN.to_owned(),
            },
        },
        snapshot: None,
        version: 1,
        said: Said::Found(r#"{"format":1,"kind":"other"}"#.to_owned()),
    };
    rig.core
        .with_library(|_, library| {
            library
                .store_artist_document(document, Some(PersonId::MusicBrainz(wren)), |_, _| true)
                .unwrap();
        })
        .unwrap();
    assert_eq!(rig.told(), [LibraryChange::Credits]);
    rig.stop().await;
}

/// The cache loses a credited person's portrait while the album stays in focus.
/// Requesting it reports 404, emits `credits` (not `artwork`), and wakes `Stage::Artwork`
/// to re-download and show the portrait again without refocusing or restarting.
#[tokio::test]
async fn lost_portrait_while_focused_is_downloaded_again() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Photography By", "72", "Ada Quill")]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    let first: ritornel_contract::ImageId =
        serde_json::from_value(credits["sections"][0]["entries"][0]["imageId"].clone()).unwrap();
    assert_eq!(rig.shown(), 1);
    assert_eq!(rig.fakes.asked_about_people().0.len(), 2);
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    rig.told();
    let shown = rig.core.artwork().shown.subscribe();
    for entry in std::fs::read_dir(rig.scratch.path().join("data/cache/pictures")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert_eq!(
        rig.core.cover(first.into(), 64).await,
        Err(crate::NoCover::NotFound)
    );
    until("re-downloaded", || {
        rig.fakes.asked_about_people().0.len() == 3 && rig.shown() == 1
    })
    .await;
    rig.settled().await;
    let after = rig.credits(1);
    let second: ritornel_contract::ImageId =
        serde_json::from_value(after["sections"][0]["entries"][0]["imageId"].clone()).unwrap();
    assert_ne!(second, first);
    let events = rig.told();
    assert!(!events.is_empty());
    assert!(
        events.iter().all(|of| *of == LibraryChange::Credits),
        "{events:?}"
    );
    assert!(!shown.has_changed().unwrap());
    rig.stop().await;
}

/// The cache may lose a picture. The next look at the album has it back.
#[tokio::test]
async fn lost_portrait_is_downloaded_again() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Photography By", "72", "Ada Quill")]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    rig.read_through(1).await;
    assert_eq!(rig.shown(), 1);
    rig.stop().await;
    std::fs::remove_dir_all(rig.scratch.path().join("data/cache/pictures")).unwrap();
    rig.reopen(ON, "").await;
    let covers = rig.core.covers();
    let reconciled = rig
        .core
        .with_library(|server, library| covers.reconcile_displayed_artwork(library, server));
    reconciled.unwrap().unwrap();
    assert_eq!(rig.shown(), 0);
    assert_eq!(rig.rows("SELECT mime_type FROM image"), [""; 0]);
    let asked = rig.fakes.asked_about_people().0.len();
    rig.start();
    rig.settled().await;
    assert_eq!(rig.fakes.asked_about_people().0.len(), asked);
    rig.read_through(1).await;
    assert_eq!(rig.shown(), 1);
    // Only the picture is asked for.
    assert_eq!(rig.fakes.asked_about_people().0.len(), asked + 1);
    rig.stop().await;
}

/// A portrait that goes while the credits are read is still in the state that they are
/// read from, whose revision the answer has.
#[tokio::test]
async fn portraits_are_of_the_state_of_the_credits() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Photography By", "72", "Ada Quill")]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    rig.read_through(1).await;
    rig.stop().await;
    let ada = PersonId::Discogs(72);
    let album = serde_json::from_value(rig.tile(1)["ref"].clone()).unwrap();
    let found = rig.core.with_library(|_, library| {
        let shown = library.artwork_record(ArtworkOf::Person(ada)).unwrap();
        let shown = shown.unwrap().shown.unwrap();
        let before = library.revisions().unwrap().0;
        let found = library.credits_snapshot(|at| {
            let evidence = at
                .evidence(album, true, &["musicbrainz"], links_in)?
                .unwrap();
            library.hide_artwork(ArtworkOf::Person(ada), shown)?;
            let portraits = at.portraits(&BTreeSet::from([ada]), |_| true)?;
            Ok((evidence.library_revision, portraits.shown.len()))
        });
        assert_ne!(library.revisions().unwrap().0, before);
        (found.unwrap(), before)
    });
    let (found, before) = found.unwrap();
    assert_eq!(found, (before, 1));
    assert_eq!(rig.shown(), 0);
}

/// What is stored shows without anybody being asked.
#[tokio::test]
async fn stored_portrait_shows_with_lookups_off() {
    let fakes = Fakes::start();
    fakes.credits(1, &[], &[("Photography By", "72", "Ada Quill")]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    rig.read_through(1).await;
    rig.reopen(OFF, "").await;
    assert_eq!(credited(&rig.credits(1)), [("Ada Quill", true)]);
}

#[tokio::test]
async fn build_that_cannot_crop_asks_nobody() {
    let fakes = Fakes::start();
    let printed = [("Photography By", "72", "Ada Quill")];
    fakes.credits(1, &[("producer", WREN, "Wren Calloway")], &printed);
    fakes.knows(WREN, json!("Person"), Some("Q42"), None);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    rig.stop().await;
    let mut services = rig.fakes.services(ON, "");
    services.providers.artwork.as_mut().unwrap().cuts_artists = false;
    (rig.core, rig.session) = reopened(&rig.core, &rig.scratch, services);
    rig.start();
    rig.settled().await;
    let credits = rig.read_through(1).await;
    assert_eq!(
        credited(&credits),
        [("Wren Calloway", false), ("Ada Quill", false)]
    );
    assert_eq!(rig.fakes.asked_about_people(), (vec![], [0; 3]));
    rig.stop().await;
}

#[tokio::test]
async fn rule_that_is_off_is_not_gone_by() {
    let fakes = Fakes::start();
    fakes.knows(WREN, json!("Person"), Some("Q42"), Some(72));
    fakes.has_commons((1500, 900), &face());
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = produced_by(fakes).await;
    rig.stop().await;
    let mut services = rig.fakes.services(ON, "");
    let off = "wikimedia.wikidata.on = false".parse().unwrap();
    let policy = ritornel_engine::artwork::ArtworkPolicy::effective(ArtworkRole::Person, &off);
    services.providers.artwork.as_mut().unwrap().policies.person = policy.unwrap();
    (rig.core, rig.session) = reopened(&rig.core, &rig.scratch, services);
    rig.start();
    let credits = rig.read_through(1).await;
    assert_eq!(credited(&credits), [("Wren Calloway", true)]);
    assert_eq!(sources(&credits), ["discogs"]);
    assert_eq!(rig.fakes.wikimedia.seen().len(), 0);
    rig.stop().await;
}

/// A person linked to a Wikidata band item rejects Wikimedia without asking Commons
/// and falls through to Discogs; the same holds for a group linked to a human item.
#[tokio::test]
async fn wikidata_entity_kind_mismatch_falls_through_to_discogs() {
    for (mb_kind, wd_class) in [(json!("Person"), "Q215380"), (json!("Group"), "Q5")] {
        let fakes = Fakes::start();
        fakes.knows(WREN, mb_kind.clone(), Some("Q42"), Some(72));
        fakes.has_commons((1500, 900), &face());
        fakes.wikidata_kind("Q42", wd_class);
        fakes.has_at_discogs(72, &[face()]);
        let mut rig = produced_by(fakes).await;
        let credits = rig.read_through(1).await;
        assert_eq!(credited(&credits), [("Wren Calloway", true)], "{mb_kind}");
        assert_eq!(sources(&credits), ["discogs"], "{mb_kind}");
        // Wikimedia ran only P18 + P31 and never fetched Commons imageinfo or bytes.
        assert_eq!(rig.fakes.wikimedia.seen().len(), 2, "{mb_kind}");
        rig.stop().await;
    }
}

/// An untyped Discogs-only credit appearing solely under Business or Artwork stops
/// when the primary image has no face, without downloading secondary candidates.
/// Real managers and booking agents whose primary image has a face still succeed.
#[tokio::test]
async fn business_and_artwork_discogs_only_require_face_on_primary() {
    let fakes = Fakes::start();
    let printed = [
        ("Management", "72", "Wren Calloway"),
        ("Booking", "73", "Ada Quill"),
        ("Management", "74", "Harbor Collective"),
        ("Design", "75", "Northstar Craft"),
        ("Management", "76", "agency.com"),
        ("Booking", "77", "Harbor Talent LLC"),
        ("Management", "78", "Bramble Management (2)"),
        ("Booking", "79", "booking@example.co.uk"),
    ];
    fakes.credits(1, &[], &printed);
    fakes.has_at_discogs(72, &[face()]);
    fakes.has_at_discogs(73, &[face()]);
    // Faceless primary followed by a faced secondary: must stop at primary.
    fakes.has_at_discogs(74, &[square(900, RED), face()]);
    fakes.has_at_discogs(75, &[square(900, RED), face()]);
    for id in 76..=79 {
        fakes.has_at_discogs(id, &[face()]);
    }
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    let shown: BTreeMap<_, _> = credited(&credits).into_iter().collect();
    assert_eq!(shown.get("Wren Calloway"), Some(&true));
    assert_eq!(shown.get("Ada Quill"), Some(&true));
    assert_eq!(shown.get("Harbor Collective"), Some(&false));
    assert_eq!(shown.get("Northstar Craft"), Some(&false));
    assert_eq!(shown.get("agency.com"), Some(&false));
    assert_eq!(shown.get("Harbor Talent LLC"), Some(&false));
    assert_eq!(shown.get("Bramble Management"), Some(&false));
    assert_eq!(shown.get("booking@example.co.uk"), Some(&false));
    let (asked, _) = rig.fakes.asked_about_people();
    // Primary downloaded for 74 & 75, never secondary (`-1.png`); orgs 76..=79 never asked.
    assert!(
        asked.contains(&"/pictures/74-0.png".to_owned()),
        "{asked:?}"
    );
    assert!(
        !asked.contains(&"/pictures/74-1.png".to_owned()),
        "{asked:?}"
    );
    assert!(
        asked.contains(&"/pictures/75-0.png".to_owned()),
        "{asked:?}"
    );
    assert!(
        !asked.contains(&"/pictures/75-1.png".to_owned()),
        "{asked:?}"
    );
    for id in 76..=79 {
        assert!(
            !asked
                .iter()
                .any(|path| path.contains(&format!("/artists/{id}"))),
            "organization {id} was asked: {asked:?}"
        );
    }
    rig.stop().await;
}

/// Credits reuse an existing library artist portrait matched by MBID or verified
/// MusicBrainz -> Discogs link without issuing new person-portrait downloads.
#[tokio::test]
async fn library_artist_portrait_is_reused_in_album_credits() {
    let fakes = Fakes::start();
    fakes.credits(1, &[("producer", ARTIST, "Wren Calloway")], &[]);
    fakes.credits(2, &[], &[("Drums", "72", "Wren Calloway")]);
    fakes.is_a(json!("Person"), None, Some(72));
    fakes.has_fanart(&[face()], &[]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        write_by(music, "Low Tide", "Wren Calloway", Some(ARTIST));
        write_tagged(music, "Album 1", &release_id(1));
        write_tagged(music, "Album 2", &release_id(2));
    });
    rig.start();
    rig.settled().await;
    let artists = rig.call("artists.list", json!({}));
    let wren = artists["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "Wren Calloway")
        .expect("library artist Wren Calloway");
    let artist_art: ritornel_contract::ImageId =
        serde_json::from_value(wren["imageId"].clone()).expect("library artist portrait");
    let discogs_before = rig.fakes.asked_about_people().0.len();
    for n in [1, 2] {
        let credits = rig.read_through(n).await;
        assert_eq!(credited(&credits), [("Wren Calloway", true)], "album {n}");
        let entry = &credits["sections"][0]["entries"][0];
        let shown: ritornel_contract::ImageId =
            serde_json::from_value(entry["imageId"].clone()).unwrap();
        assert_eq!(
            shown, artist_art,
            "album {n} reused library artist portrait"
        );
    }
    assert_eq!(rig.fakes.asked_about_people().0.len(), discogs_before);
    assert_eq!(rig.shown(), 0);
    rig.stop().await;
}

/// Refreshing the artist's old crop must not start a second search for a credit.
#[tokio::test]
async fn credit_keeps_reusing_an_artist_crop_during_an_outage() {
    let fakes = Fakes::start();
    fakes.credits(1, &[("producer", ARTIST, "Wren Calloway")], &[]);
    fakes.is_a(json!("Person"), None, Some(72));
    fakes.has_fanart(&[face()], &[]);
    fakes.fanarttv.reply("thumb/0.png".to_owned(), 503, &[], "");
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        write_by(music, "Low Tide", "Wren Calloway", Some(ARTIST));
        write_tagged(music, "Album 1", &release_id(1));
    });
    rig.start();
    rig.settled().await;
    let of = rig
        .core
        .with_library(|_, library| {
            library
                .artwork_wanted(ArtworkRole::Portrait)
                .unwrap()
                .remove(0)
                .of
                .of
        })
        .unwrap();
    let old = crops::show_old(&rig, of, image::ImageFormat::Png);
    rig.reopen(ON, "").await;
    rig.start();
    rig.settled().await;
    let before = rig.fakes.asked_about_people().0;
    let credits = rig.read_through(1).await;
    let shown: ritornel_contract::ImageId =
        serde_json::from_value(credits["sections"][0]["entries"][0]["imageId"].clone()).unwrap();
    assert_eq!(Id::from(shown), old);
    assert_eq!(rig.fakes.asked_about_people().0, before);
    assert_eq!(rig.shown(), 0);
    rig.stop().await;
}

/// Verified MusicBrainz -> Discogs links reuse the shown MusicBrainz portrait at read
/// time so the Discogs image URL is fetched once instead of twice across the two keys.
#[tokio::test]
async fn shared_download_across_verified_mbid_and_discogs_fetches_once() {
    let fakes = Fakes::start();
    fakes.credits(1, &[("producer", WREN, "Wren Calloway")], &[]);
    fakes.credits(2, &[], &[("Drums", "72", "Wren Calloway")]);
    fakes.knows(WREN, json!("Person"), None, Some(72));
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(2, fakes);
    rig.settled().await;
    let first = rig.read_through(1).await;
    assert_eq!(credited(&first), [("Wren Calloway", true)]);
    let second = rig.read_through(2).await;
    assert_eq!(credited(&second), [("Wren Calloway", true)]);
    let (at_discogs, _) = rig.fakes.asked_about_people();
    let downloads = at_discogs
        .iter()
        .filter(|path| path.starts_with("/pictures/72-0.png"))
        .count();
    assert_eq!(downloads, 1, "{at_discogs:?}");
    rig.stop().await;
}

/// Bands whose names contain industry words (`Company`, `Agency`, `Society`) keep full
/// portrait eligibility under Performers, both with and without a MusicBrainz ID.
#[tokio::test]
async fn bands_with_industry_words_in_performers_get_portraits() {
    let fakes = Fakes::start();
    let recorded = [("performer", WREN, "Hollow Company")];
    let printed = [
        ("Performer", "72", "The Agency"),
        ("Performer", "73", "Iron Label Society"),
    ];
    fakes.credits(1, &recorded, &[]);
    fakes.credits(2, &[], &printed);
    fakes.knows(WREN, json!("Group"), Some("Q42"), None);
    fakes.has_commons((1500, 900), &face());
    fakes.has_at_discogs(72, &[face()]);
    fakes.has_at_discogs(73, &[face()]);
    let mut rig = Rig::started(2, fakes);
    rig.settled().await;
    let first = rig.read_through(1).await;
    assert_eq!(credited(&first), [("Hollow Company", true)], "{first}");
    let second = rig.read_through(2).await;
    let shown: BTreeMap<_, _> = credited(&second).into_iter().collect();
    assert_eq!(shown.get("The Agency"), Some(&true), "{second}");
    assert_eq!(shown.get("Iron Label Society"), Some(&true), "{second}");
    rig.stop().await;
}

/// An explicit library-artist hide (`override_own = 1` with no image) suppresses portraits
/// in album credits — even if a `person_portrait` row is already cached — and triggers no
/// follow-up lookup (with or without a cached `person_portrait`).
#[tokio::test]
async fn explicit_artist_hide_suppresses_credits_and_lookups() {
    let fakes = Fakes::start();
    fakes.credits(1, &[("producer", ARTIST, "Wren Calloway")], &[]);
    fakes.credits(2, &[], &[("Drums", "72", "Wren Calloway")]);
    fakes.is_a(json!("Person"), None, Some(72));
    fakes.has_fanart(&[face()], &[]);
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        write_by(music, "Low Tide", "Wren Calloway", Some(ARTIST));
        write_tagged(music, "Album 1", &release_id(1));
        write_tagged(music, "Album 2", &release_id(2));
    });
    rig.start();
    rig.settled().await;

    // Listener explicitly hides Wren Calloway's library artist portrait (`choice = "none"`).
    let artists = rig.call("artists.list", json!({}));
    let wren_id = artists["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "Wren Calloway")
        .expect("library artist Wren Calloway")["artistId"]
        .clone();
    let seen = rig.call(
        "artwork.offers",
        json!({"subject": {"type": "artist_portrait", "artistId": wren_id}}),
    );
    let command = CommandId::from(rig.core.new_id().unwrap());
    rig.call(
        "artwork.choose",
        json!({
            "commandId": command,
            "target": seen["target"],
            "seen": seen["seen"],
            "choice": {"type": "none"},
        }),
    );
    rig.settled().await;

    // Neither MBID nor verified Discogs-only credit shows a portrait or triggers lookups.
    let before = rig.fakes.asked_about_people();
    for n in [1, 2] {
        let credits = rig.read_through(n).await;
        assert_eq!(credited(&credits), [("Wren Calloway", false)], "album {n}");
    }
    assert_eq!(rig.fakes.asked_about_people(), before);

    // Even with a pre-existing cached `person_portrait` row, the explicit hide wins.
    let cached_id = rig
        .core
        .with_library(|_, library| {
            library.write(
                ritornel_engine::WriteRequest {
                    method: "test.cache_person",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_engine::WriteScope::NonCatalog,
                    ritornel_engine::InvalidationSet::NONE,
                ),
                |write| {
                    write.connection().execute(
                        "INSERT INTO artwork_display
                           (subject_kind, subject_key, image_id, source, reference,
                            edition_unsure, shown_at_ms, rev)
                         SELECT 'person_portrait', ?1, id, 'discogs', 'cached', 0, ?2, ?3
                         FROM image LIMIT 1",
                        (
                            format!("musicbrainz:artist:{ARTIST}"),
                            write.now_ms(),
                            write.rev(),
                        ),
                    )?;
                    Ok(String::new())
                },
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    cached_id.unwrap();
    for n in [1, 2] {
        let credits = rig.read_through(n).await;
        assert_eq!(credited(&credits), [("Wren Calloway", false)], "cached {n}");
    }
    assert_eq!(rig.fakes.asked_about_people(), before);
    rig.stop().await;
}

/// When MusicBrainz classifies an artist as `Other` and links them to a Discogs ID,
/// opening an album with a Discogs-only credit for that ID suppresses the portrait and
/// performs no Discogs portrait lookup.
#[tokio::test]
async fn verified_other_subject_suppresses_linked_discogs_credit_lookup() {
    let fakes = Fakes::start();
    fakes.credits(1, &[("producer", WREN, "Wren Calloway")], &[]);
    fakes.credits(2, &[], &[("Drums", "72", "Wren Calloway")]);
    fakes.knows(WREN, json!("Character"), None, Some(72));
    fakes.has_at_discogs(72, &[face()]);
    let mut rig = Rig::started(2, fakes);
    rig.settled().await;

    // Album 1 learns from MusicBrainz that WREN is `Character` (Other) linked to Discogs 72.
    let first = rig.read_through(1).await;
    assert_eq!(credited(&first), [("Wren Calloway", false)]);
    // Album 2 credits Discogs 72 directly: suppressed via the verified link, zero Discogs calls.
    let second = rig.read_through(2).await;
    assert_eq!(credited(&second), [("Wren Calloway", false)]);
    let (at_discogs, _) = rig.fakes.asked_about_people();
    assert_eq!(at_discogs, [""; 0]);
    rig.stop().await;
}

/// Structured negative and rejection outcomes distinguish artist 404, missing asset 404,
/// unreadable/corrupt bytes, and faceless candidates without turning 404 into retries.
#[tokio::test]
async fn rejected_candidates_drop_with_distinct_outcomes() {
    let fakes = Fakes::start();
    let printed = [
        ("Drums", "72", "Ada Quill"),
        ("Drums", "73", "Tom Reed"),
        ("Drums", "74", "Bram Holt"),
        ("Drums", "75", "Lark Reed"),
    ];
    fakes.credits(1, &[], &printed);
    // 72: 404 on image asset.
    let gone_url = format!("{}pictures/72-0.png", fakes.discogs.base_url());
    fakes.discogs.file("pictures/72-0.png", 404, &[]);
    fakes.discogs.artist(
        72,
        200,
        &json!({
            "id": 72,
            "images": [{"type": "primary", "uri": gone_url, "width": 500, "height": 500}],
        })
        .to_string(),
    );
    // 73: non-image bytes (decode failure).
    fakes.has_at_discogs(73, &[b"not-a-picture".to_vec()]);
    // 74: valid image without a face.
    fakes.has_at_discogs(74, &[square(600, RED)]);
    // 75: artist 404 stored as negative `not_there`, not a retryable failure.
    fakes
        .discogs
        .artist(75, 404, r#"{"message":"Artist not found."}"#);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.read_through(1).await;
    assert_eq!(
        credited(&credits),
        [
            ("Ada Quill", false),
            ("Bram Holt", false),
            ("Lark Reed", false),
            ("Tom Reed", false),
        ]
    );
    let statuses = "SELECT status FROM artwork_offer WHERE subject_kind = 'person_portrait'
                    ORDER BY subject_key";
    assert_eq!(rig.rows(statuses), ["dropped", "dropped", "dropped"]);
    let not_found_outcome = "SELECT outcome FROM artwork_lookup
                             WHERE subject_kind = 'person_portrait'
                               AND subject_key = 'discogs:artist:75'";
    assert_eq!(rig.rows(not_found_outcome), ["not_there"]);
    let (asked, _) = rig.fakes.asked_about_people();
    assert_eq!(
        asked
            .iter()
            .filter(|path| path.as_str() == "/artists/75")
            .count(),
        1,
        "{asked:?}"
    );
    // Re-reading does not retry the 404 artist or any dropped offer.
    rig.read_through(1).await;
    assert_eq!(rig.fakes.asked_about_people().0, asked);
    rig.stop().await;
}

/// Whoever leads, with whether they are a member of the band.
fn lead(credits: &Value) -> Vec<(&str, bool)> {
    let lead = credits["lead"].as_array().into_iter().flatten();
    lead.map(|of| (of["name"].as_str().unwrap(), of["bandMember"] == true))
        .collect()
}

/// A song that Wren wrote and plays on and Bram plays on, by a band that MusicBrainz has
/// told of. Only Wren is known to have been in it by then.
async fn by_a_band() -> Rig {
    let fakes = Fakes::start();
    let recorded = [
        ("performer", WREN, "Wren Calloway"),
        ("writer", WREN, "Wren Calloway"),
        ("performer", BRAM, "Bram Ostler"),
    ];
    fakes.credits_by((ARTIST, "Fern Depot"), 1, &recorded, &[]);
    fakes.has_members(ARTIST, &[(WREN, Some("1980")), (BRAM, None)]);
    let rig = Rig::started(1, fakes);
    rig.settled().await;
    rig
}

#[tokio::test]
async fn members_at_the_time_lead_the_page() {
    let mut rig = by_a_band().await;
    let credits = rig.credits(1);
    assert_eq!(lead(&credits), [("Wren Calloway", true)]);
    let roles = credits["lead"][0]["roles"].as_array().unwrap().iter();
    let roles: Vec<_> = roles.map(|of| of["text"].as_str().unwrap()).collect();
    assert_eq!(roles, ["Performer", "Writer"]);
    // Nobody says when he was in it, so he is marked and stays where he was.
    assert_eq!(credited(&credits), [("Bram Ostler", false)]);
    assert_eq!(credits["sections"][0]["entries"][0]["bandMember"], true);
    rig.stop().await;
}

/// The page may be open since before the lookup, and nothing else tells of it.
#[tokio::test]
async fn another_lineup_tells_of_the_credits() {
    use ritornel_source::{MemberLink, SubjectLinks};

    let mut rig = by_a_band().await;
    let store = |wikidata: Option<&str>, members: &[&str]| {
        let member = |mbid: &&str| MemberLink {
            mbid: (*mbid).to_owned(),
            begin_year: Some(1980),
            end_year: None,
            ended: false,
            guest_or_touring: false,
        };
        let links = SubjectLinks {
            kind: SubjectKind::Group,
            wikidata: wikidata.map(str::to_owned),
            discogs: None,
            members: members.iter().map(member).collect(),
        };
        let band = Identifier {
            scheme: "musicbrainz:artist".to_owned(),
            value: ARTIST.to_owned(),
        };
        let store = |library: &LibraryStore| {
            ritornel_engine::artist_links::store_links(library, "musicbrainz", band, Some(links))
        };
        let stored = rig.core.with_library(|_, library| store(library));
        stored.unwrap().unwrap();
        rig.told()
    };
    rig.told();
    assert_eq!(store(None, &[WREN, BRAM]), [LibraryChange::Credits]);
    assert_eq!(store(None, &[WREN, BRAM]), []);
    assert_eq!(store(Some("Q42"), &[WREN, BRAM]), []);
    let credits = rig.credits(1);
    let names: Vec<_> = lead(&credits).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["Bram Ostler", "Wren Calloway"]);
    rig.stop().await;
}

/// It would show an album without its band, as it does not know of `lead`.
#[tokio::test]
async fn client_of_an_earlier_contract_has_the_lead_under_the_headings() {
    let mut rig = by_a_band().await;
    for (version, leads) in [(27, false), (28, true)] {
        let hello = json!({"name": "a client", "version": "1", "kind": "desktop",
            "contractVersion": version, "minContractVersion": 25});
        rig.call("server.hello", hello);
        let credits = rig.credits(1);
        assert_eq!(credits.get("lead").is_some(), leads, "{version}");
        let sections = credits["sections"].as_array().unwrap().iter();
        let headings: Vec<_> = sections.map(|of| of["heading"].as_str().unwrap()).collect();
        let expected = match leads {
            true => vec!["performers"],
            false => vec!["performers", "writing"],
        };
        assert_eq!(headings, expected, "{version}");
        assert_eq!(
            credited(&credits).len(),
            if leads { 1 } else { 3 },
            "{version}"
        );
    }
    rig.stop().await;
}

#[tokio::test]
async fn solo_artist_leads_their_album() {
    let fakes = Fakes::start();
    let recorded = [
        ("writer", ARTIST, "Wren Calloway"),
        ("performer", BRAM, "Bram Ostler"),
    ];
    fakes.credits_by((ARTIST, "Fern Depot"), 1, &recorded, &[]);
    fakes.is_a(json!("Person"), None, None);
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    let credits = rig.credits(1);
    assert_eq!(lead(&credits), [("Wren Calloway", false)]);
    assert_eq!(credited(&credits), [("Bram Ostler", false)]);
    rig.stop().await;
}

/// The library has the band by two names, which only what the albums are matched to says.
#[tokio::test]
async fn other_albums_of_the_band_by_another_name_do_not_count() {
    const COLE: &str = "0000000d-0000-4000-8000-000000000000";
    let fakes = Fakes::start();
    let act = release_id(801);
    let both = [("performer", BRAM, "Bo"), ("performer", COLE, "Cy")];
    fakes.credits_by((ARTIST, "Fern Depot"), 1, &both, &[]);
    fakes.credits_by((ARTIST, "Moss Arcade"), 2, &[], &[]);
    fakes.credits_by((&act, "Act"), 3, &[("performer", COLE, "Cy")], &[]);
    fakes.has_members(ARTIST, &[(BRAM, None)]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        for (n, act) in [(1, "Fern Depot"), (2, "Moss Arcade"), (3, "Act")] {
            let album = format!("Album {n}");
            crate::identifying::tests::write_tagged_by(music, &album, &release_id(n), act);
        }
    });
    rig.start();
    rig.settled().await;
    let credits = rig.credits(1);
    let names: Vec<_> = credited(&credits).into_iter().map(|(of, _)| of).collect();
    assert_eq!(names, ["Cy", "Bo"]);
    rig.stop().await;
}

/// People on as many tracks go by how much else of the library they are on.
#[tokio::test]
async fn library_decides_between_equals() {
    const COLE: &str = "0000000d-0000-4000-8000-000000000000";
    const DORA: &str = "0000000e-0000-4000-8000-000000000000";
    const EDDA: &str = "0000000f-0000-4000-8000-000000000000";
    let fakes = Fakes::start();
    let everybody = [
        ("performer", BRAM, "Ada"),
        ("performer", COLE, "Bo"),
        ("performer", DORA, "Cy"),
        ("performer", EDDA, "Di"),
    ];
    // Each is by somebody else, or none of them would count.
    let acts = [1, 2, 3].map(|n| (release_id(800 + n), format!("Act {n}")));
    let by = |n: usize| (&*acts[n - 1].0, &*acts[n - 1].1);
    fakes.credits_by(by(1), 1, &everybody, &[]);
    // Cy is credited on another album, and Di is in the band of one.
    fakes.credits_by(by(2), 2, &[("performer", DORA, "Cy")], &[]);
    // Bo is only mentioned on a third, which is no part in it.
    fakes.credits_by(by(3), 3, &[("mystery", COLE, "Bo")], &[]);
    fakes.has_members(ARTIST, &[(EDDA, None)]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        write_by(music, "Low Tide", "Moss Arcade", Some(ARTIST));
        for n in 1..=3 {
            let (album, (_, act)) = (format!("Album {n}"), &acts[n as usize - 1]);
            crate::identifying::tests::write_tagged_by(music, &album, &release_id(n), act);
        }
    });
    rig.start();
    rig.settled().await;
    let names = |credits: &Value| -> Vec<String> {
        let credited = credited(credits).into_iter();
        credited.map(|(name, _)| name.to_owned()).collect()
    };
    assert_eq!(names(&rig.credits(1)), ["Di", "Cy", "Ada", "Bo"]);
    rig.stop().await;
}
