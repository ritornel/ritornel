//! What a listener has an album show, and what becomes of that.

use ritornel_contract::{ErrorCode, RpcError};
use ritornel_engine::WriteRequest;
use ritornel_engine::artwork::{NewChoice, PickedPicture};

use super::*;

impl Rig {
    pub(super) fn chooser(&self, n: u32) -> Value {
        let subject = json!({"type": "album_cover", "album": self.tile(n)["ref"]});
        self.call("artwork.offers", json!({ "subject": subject }))
    }

    /// Has every service asked about the album number `n`, and waits for them.
    pub(super) async fn looked(&self, n: u32) -> Value {
        self.look(n);
        self.look_is_over(n).await;
        self.chooser(n)
    }

    pub(super) fn look(&self, n: u32) -> bool {
        let release = ritornel_contract::ReleaseId::from(self.page(n).release_id);
        let target = json!({"type": "album_cover", "releaseId": release});
        let params = json!({"commandId": self.command(), "target": target});
        self.call("artwork.look", params)["looking"] == true
    }

    pub(super) async fn look_is_over(&self, n: u32) {
        until("looked", || {
            let offers = self.chooser(n);
            let mut keys = offers["keys"].as_array().unwrap().iter();
            offers["pickState"] != "asking" && !keys.any(|key| key["state"] == "asking")
        })
        .await;
    }

    fn command(&self) -> CommandId {
        self.core.new_id().unwrap().into()
    }

    /// Chooses for an album whose covers were seen like this.
    fn choose_artwork(&self, seen: &Value, choice: Value) -> Result<Value, RpcError> {
        let params = json!({"commandId": self.command(), "target": seen["target"],
            "seen": seen["seen"], "choice": choice});
        let chosen = self.answer("artwork.choose", params)?;
        assert!(chosen["libraryRevision"].is_u64(), "{chosen}");
        Ok(chosen["decisionId"].clone())
    }

    /// The same as the covers of the album number 1 are now.
    pub(super) fn chooses(&self, choice: Value) -> Value {
        self.choose_artwork(&self.chooser(1), choice).unwrap()
    }

    /// Picks the cover of the album number 1 that this service has, as nth.
    pub(super) fn picks(&self, source: &str, nth: usize) -> Value {
        let offers = self.chooser(1);
        let tiles = offers["tiles"].as_array().unwrap().iter();
        let mut of_source = tiles.filter(|tile| tile["sources"][0]["key"] == source);
        let tile = of_source.nth(nth).unwrap();
        self.chooses(json!({"type": "tile", "tileId": tile["tileId"]}))
    }

    /// Picks the picture that its source names so, as a record may have it that another
    /// version wrote.
    pub(super) fn picks_as(
        &self,
        subject: &Value,
        asset: &str,
        change: impl Fn(&mut PickedPicture),
    ) -> Value {
        let picked = self.core.with_library(|server, library| {
            let of = serde_json::from_value(subject.clone()).unwrap();
            let found = chooser(&self.core, server, library, of);
            let Chooser { choices, tiles, .. } = found.unwrap().unwrap();
            let mut picks = tiles.tiles.into_iter().filter_map(|tile| tile.pick);
            let mut pick = picks.find(|pick| pick.asset == asset).unwrap();
            pick.credit = Some("Data by Tin".to_owned());
            pick.link = Some("https://tin.example/about/2".to_owned());
            change(&mut pick);
            let request = WriteRequest {
                method: "test.choose",
                command: None,
                client: None,
            };
            let seen = (choices.record.of.of, choices.seen);
            let finish = |_, _| String::new();
            library.choose_artwork(request, seen, NewChoice::Picture(pick), None, finish)
        });
        picked.unwrap().unwrap();
        self.call("artwork.offers", json!({ "subject": subject }))["decisionId"].clone()
    }

    /// The same for the second cover of the archive.
    fn picks_second_as(&self, change: impl Fn(&mut PickedPicture)) -> Value {
        let subject = json!({"type": "album_cover", "album": self.tile(1)["ref"]});
        self.picks_as(&subject, "2", change)
    }

    /// Stops it, and has the cache lose every picture, as after a restore.
    pub(super) async fn lose_pictures(&mut self) {
        self.stop().await;
        std::fs::remove_dir_all(self.scratch.path().join("data/cache/pictures")).unwrap();
    }

    pub(super) fn undoes(&self, decision: &Value) -> Result<Value, RpcError> {
        let params = json!({"commandId": self.command(), "decisionId": decision});
        self.answer("artwork.undo", params)
    }

    /// What is in force, and which tiles are chosen.
    pub(super) fn in_force(&self) -> (String, Vec<bool>) {
        let offers = self.chooser(1);
        let tiles = offers["tiles"].as_array().unwrap().iter();
        let chosen = tiles.map(|tile| tile["isChosen"] == true).collect();
        (offers["inForce"].as_str().unwrap().to_owned(), chosen)
    }

    pub(super) fn own_art(&self) -> Vec<String> {
        self.rows(
            "SELECT coalesce(hex(p.content_hash), 'none') FROM release r
             LEFT JOIN image p ON p.id = r.display_image_id",
        )
    }

    pub(super) async fn scanned_until(&self, what: &str, is_so: impl Fn(&Self) -> bool) {
        self.rescan();
        until(what, || !self.core.is_scanning() && is_so(self)).await;
    }

    pub(super) fn cover_file(&self) -> std::path::PathBuf {
        self.scratch.path().join("music/Album 1/cover.png")
    }
}

fn is_stale(answer: Result<Value, RpcError>) -> bool {
    answer.is_err_and(|error| error.known_kind() == ErrorCode::PlanStale)
}

/// An album that the archive has two covers for and iTunes another, each downloaded.
/// The first shows.
async fn choosing() -> Rig {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let fronts = [("1", RED), ("2", GREEN)];
    fakes.has_fronts(&format!("release/{}", release_id(1)), &fronts);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &fronts[..1]);
    fakes.has_albums("search", &[("Album 1", BLUE)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    rig.settled().await;
    rig.looked(1).await;
    rig.settled().await;
    rig
}

#[tokio::test]
async fn each_act_is_undone() {
    let mut rig = choosing().await;
    let shows = async |colour| is_near(rig.colour(1).await, colour);
    assert!(shows(RED).await);
    assert_eq!(rig.in_force(), ("automatic".into(), vec![false; 3]));
    let tiles = rig.chooser(1)["tiles"].clone();
    let sizes = tiles.as_array().unwrap().iter();
    let sizes = sizes.map(|of| (of["width"].clone(), of["isAutomatic"].clone()));
    let expected = [true, false, false].map(|is_first| (json!(SIDE), json!(is_first)));
    assert_eq!(sizes.collect::<Vec<_>>(), expected);

    let before = rig.chooser(1);
    let second = rig.picks("coverartarchive", 1);
    assert!(shows(GREEN).await);
    let page = rig.call("albums.get", json!({"ref": rig.tile(1)["ref"]}));
    let source = json!({"source": "coverartarchive", "editionUnsure": false});
    assert_eq!(page["coverSource"], source);
    let offers = rig.chooser(1);
    let art = json!(rig.page(1).tile.image_id);
    assert_eq!(art, offers["tiles"][1]["imageId"]);
    assert_eq!(offers["decisionId"], second);
    assert_eq!(rig.in_force(), ("picked".into(), vec![false, true, false]));
    // It was another state that this one was shown.
    let none = json!({"type": "none"});
    assert!(is_stale(rig.choose_artwork(&before, none.clone())));
    rig.undoes(&second).unwrap();
    assert!(shows(RED).await);
    assert_eq!(rig.in_force().0, "automatic");
    let twice = rig.undoes(&second).unwrap_err();
    assert_eq!(twice.known_kind(), ErrorCode::Invalid);

    // One choice in place of another, which its undo puts back.
    rig.picks("itunes", 0);
    assert!(shows(BLUE).await);
    let nothing = rig.chooses(none);
    assert_eq!(rig.page(1).tile.image_id, None);
    assert_eq!(rig.page(1).cover_source, None);
    assert_eq!(rig.in_force(), ("none".into(), vec![false; 3]));
    rig.undoes(&nothing).unwrap();
    assert!(shows(BLUE).await);
    assert_eq!(rig.in_force(), ("picked".into(), vec![false, false, true]));

    let automatic = rig.chooses(json!({"type": "automatic"}));
    assert!(shows(RED).await);
    assert_eq!(rig.in_force().0, "automatic");
    rig.undoes(&automatic).unwrap();
    assert!(shows(BLUE).await);
    // What came after it stands.
    assert!(is_stale(rig.undoes(&automatic)));
    assert!(is_stale(rig.undoes(&nothing)));
    assert_eq!(rig.in_force().0, "picked");
    rig.stop().await;
}

#[tokio::test]
async fn what_is_chosen_already_is_refused() {
    let mut rig = choosing().await;
    let refused = |choice: Value| {
        let answer = rig.choose_artwork(&rig.chooser(1), choice).unwrap_err();
        assert_eq!(answer.known_kind(), ErrorCode::Conflict);
    };
    refused(json!({"type": "automatic"}));
    rig.chooses(json!({"type": "none"}));
    refused(json!({"type": "none"}));
    rig.picks("itunes", 0);
    let tile = rig.chooser(1)["tiles"][2]["tileId"].clone();
    refused(json!({"type": "tile", "tileId": tile}));
    let unknown = json!({"type": "tile", "tileId": "0"});
    let unknown = rig.choose_artwork(&rig.chooser(1), unknown).unwrap_err();
    assert_eq!(unknown.known_kind(), ErrorCode::Invalid);
    rig.stop().await;
}

/// A client that lost the reply sends the same command again.
#[tokio::test]
async fn command_sent_again_is_answered_as_before() {
    let mut rig = choosing().await;
    let seen = rig.chooser(1);
    let params = json!({"commandId": rig.command(), "target": seen["target"],
        "seen": seen["seen"], "choice": {"type": "none"}});
    let first = rig.call("artwork.choose", params.clone());
    assert_eq!(rig.call("artwork.choose", params), first);
    let undo = json!({"commandId": rig.command(), "decisionId": first["decisionId"]});
    let undone = rig.call("artwork.undo", undo.clone());
    assert_eq!(rig.call("artwork.undo", undo), undone);
    let choices = "SELECT kind FROM curation_decision ORDER BY id";
    assert_eq!(rig.rows(choices), ["cover_choice", "withdraw"]);
    rig.stop().await;
}

/// With lookups off nothing looks for a cover, and what shows without a choice does
/// all the same.
#[tokio::test]
async fn automatic_cover_comes_back_while_lookups_are_off() {
    let mut rig = choosing().await;
    rig.reopen(OFF, "").await;
    rig.start();
    let pick = rig.picks("itunes", 0);
    rig.chooses(json!({"type": "automatic"}));
    assert!(is_near(rig.colour(1).await, RED));
    rig.chooses(json!({"type": "none"}));
    assert!(is_stale(rig.undoes(&pick)));
    rig.stop().await;
}

#[tokio::test]
async fn choice_over_own_art_is_for_display_alone() {
    let mut rig = choosing().await;
    std::fs::write(rig.cover_file(), png([90, 90, 10])).unwrap();
    rig.scanned_until("own art", |rig| rig.page(1).cover_source.is_none())
        .await;
    let own = rig.own_art();
    let offers = rig.chooser(1);
    let first = &offers["tiles"][0];
    assert_eq!(
        (&first["tileId"], &first["kind"]),
        (&json!("own"), &json!("own"))
    );
    assert_eq!(
        (&first["isAutomatic"], &first["sources"]),
        (&json!(true), &json!([]))
    );
    assert_eq!(rig.in_force(), ("own".into(), vec![false; 4]));
    rig.picks("itunes", 0);
    assert!(is_near(rig.colour(1).await, BLUE));
    assert_eq!(rig.own_art(), own);
    // The files' own is what shows without a choice.
    rig.chooses(json!({"type": "tile", "tileId": "own"}));
    assert!(is_near(rig.colour(1).await, [90, 90, 10]));
    assert_eq!(rig.in_force().0, "own");
    rig.chooses(json!({"type": "none"}));
    assert_eq!(rig.page(1).tile.image_id, None);
    assert_eq!(rig.own_art(), own);
    rig.stop().await;
}

/// It is the later word, and the pick waits until it goes.
#[tokio::test]
async fn art_that_comes_after_a_pick_goes_before_it() {
    let mut rig = choosing().await;
    rig.picks("itunes", 0);
    std::fs::write(rig.cover_file(), png([90, 90, 10])).unwrap();
    rig.scanned_until("own art", |rig| rig.in_force().0 == "own")
        .await;
    assert!(is_near(rig.colour(1).await, [90, 90, 10]));
    std::fs::remove_file(rig.cover_file()).unwrap();
    rig.scanned_until("picked", |rig| rig.in_force().0 == "picked")
        .await;
    assert!(is_near(rig.colour(1).await, BLUE));
    rig.stop().await;
}

/// The archive and Discogs have the very same file, and iTunes the same pixels in
/// another.
#[tokio::test]
async fn same_picture_from_two_sources_is_one_tile() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(RED));
    let fronts = [("1", RED), ("2", GREEN)];
    fakes.has_fronts(&format!("release/{}", release_id(1)), &fronts);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &fronts[..1]);
    fakes.has_albums("search", &[("Album 1", RED)]);
    let other_bytes = [png(RED), vec![0; 9]].concat();
    let file = "image/thumb/search1/1500x1500bb.png";
    fakes.itunes.reply(file.to_owned(), 200, &[], other_bytes);
    let mut rig = matched(1, fakes).await;
    rig.start();
    rig.settled().await;
    let offers = rig.looked(1).await;
    let tiles = offers["tiles"].as_array().unwrap();
    let sources = tiles.iter().map(|tile| {
        let sources = tile["sources"].as_array().unwrap().iter();
        let sources = sources.map(|of| (of["name"].clone(), of["editionUnsure"] == true));
        sources.collect::<Vec<_>>()
    });
    let archive = (json!("Cover Art Archive"), false);
    let merged = vec![
        archive.clone(),
        (json!("iTunes"), true),
        (json!("Discogs"), false),
    ];
    assert_eq!(sources.collect::<Vec<_>>(), [merged, vec![archive]]);
    let discogs = &tiles[0]["sources"][2];
    assert_eq!(discogs["credit"], "Data provided by Discogs");
    // The first in the order stands for it.
    rig.picks("coverartarchive", 0);
    let record = rig.rows("SELECT record FROM curation_decision");
    let record: Value = serde_json::from_str(&record[0]).unwrap();
    assert_eq!(
        (&record["source"], &record["asset"]),
        (&json!("coverartarchive"), &json!("1"))
    );
    assert_eq!(
        (&record["foundBy"], &record["width"]),
        (&json!("release"), &json!(SIDE))
    );
    assert_eq!(rig.in_force(), ("picked".into(), vec![true, false]));
    rig.stop().await;
}

/// Neither the match that it was found by, nor an offer, nor the bytes are needed for
/// it to stand.
#[tokio::test]
async fn pick_outlasts_its_match_and_a_lost_cache() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.refuse();
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, GREEN));
    let offers = rig.chooser(1);
    let tiles = offers["tiles"].as_array().unwrap();
    let picked = tiles.last().unwrap();
    assert_eq!(
        (&picked["tileId"], &picked["isChosen"]),
        (&json!("picked"), &json!(true))
    );
    assert_eq!(picked["imageId"], json!(rig.page(1).tile.image_id));
    assert_eq!(tiles.len(), 2);

    // As after a restore, with nobody to ask: nothing takes its place.
    rig.stop().await;
    let pictures = rig.scratch.path().join("data/cache/pictures");
    for file in std::fs::read_dir(&pictures).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    let asked = rig.fakes.asked_archive().len();
    rig.reopen(OFF, "").await;
    rig.start();
    assert_eq!(rig.page(1).tile.image_id, None);
    assert_eq!(rig.chooser(1)["pickState"], "off");
    assert_eq!(rig.in_force().0, "picked");
    let kept = rig.rows("SELECT override_own || ' ' || (image_id IS NULL) FROM artwork_display");
    assert_eq!(kept, ["1 1"]);

    rig.reopen(ON, "").await;
    rig.start();
    until("fetched", || rig.page(1).tile.image_id.is_some()).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    assert_eq!(rig.chooser(1)["pickState"], Value::Null);
    let asked_since = rig.fakes.asked_archive().split_off(asked);
    assert_eq!(asked_since, ["/2-1200.jpg"]);
    rig.stop().await;
}

/// The service has the picture no more. Only the listener goes back to another.
#[tokio::test]
async fn pick_that_is_gone_shows_nothing_and_says_why() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.stop().await;
    let pictures = rig.scratch.path().join("data/cache/pictures");
    std::fs::remove_dir_all(&pictures).unwrap();
    rig.fakes
        .archive
        .reply("2-1200.jpg".to_owned(), 404, &[], "gone");
    rig.reopen(ON, "").await;
    rig.start();
    until("asked", || rig.chooser(1)["pickState"] == "not_there").await;
    rig.settled().await;
    assert_eq!(rig.page(1).tile.image_id, None);
    let asked = |rig: &Rig| {
        let asked = rig.fakes.asked_archive().into_iter();
        asked.filter(|path| path == "/2-1200.jpg").count()
    };
    let before = asked(&rig);
    // Another hour changes nothing, and a listener who looks has it asked for again.
    rig.pass_time(HOUR * 2).await;
    rig.settled().await;
    assert_eq!(asked(&rig), before);
    rig.fakes
        .archive
        .reply("2-1200.jpg".to_owned(), 200, &[], png(GREEN));
    rig.looked(1).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    rig.stop().await;
}

/// It is downloaded once the service can be reached again.
#[tokio::test]
async fn pick_waits_for_a_service_that_is_down() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.stop().await;
    std::fs::remove_dir_all(rig.scratch.path().join("data/cache/pictures")).unwrap();
    rig.fakes
        .archive
        .reply("2-1200.jpg".to_owned(), 503, &[], "");
    rig.reopen(ON, "").await;
    rig.start();
    until("tried", || rig.chooser(1)["pickState"] == "not_now").await;
    rig.fakes
        .archive
        .reply("2-1200.jpg".to_owned(), 200, &[], png(GREEN));
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("fetched", || rig.page(1).tile.image_id.is_some()).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    rig.stop().await;
}

/// An undo is offered right after a choice, while more is still being found.
#[tokio::test]
async fn undo_is_not_refused_for_what_was_found_since() {
    let mut rig = choosing().await;
    let none = rig.chooses(json!({"type": "none"}));
    let before = rig.chooser(1);
    rig.fakes.has_albums("lookup", &[("Album 1", [90, 90, 10])]);
    let old = "UPDATE artwork_lookup SET asked_at_ms = 0 WHERE key_kind = 'barcode'";
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    assert_eq!(db.execute(old, []).unwrap(), 1);
    let after = rig.looked(1).await;
    assert_ne!(before["seen"], after["seen"]);
    let undone = rig.undoes(&none).unwrap();
    assert_eq!(
        (&undone["status"], undone.get("decisionId")),
        (&json!("done"), None)
    );
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

/// The other choice was made in place of this one.
#[tokio::test]
async fn undo_of_a_replaced_choice_is_stale() {
    let mut rig = choosing().await;
    let first = rig.picks("coverartarchive", 0);
    rig.picks("itunes", 0);
    assert!(is_stale(rig.undoes(&first)));
    assert!(is_near(rig.colour(1).await, BLUE));
    rig.stop().await;
}

/// Its match was refused, so nothing but the choice had its picture.
#[tokio::test]
async fn pick_without_an_offer_is_put_back_while_lookups_are_off() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.refuse();
    rig.settled().await;
    rig.reopen(OFF, "").await;
    rig.start();
    let none = rig.chooses(json!({"type": "none"}));
    rig.undoes(&none).unwrap();
    assert!(is_near(rig.colour(1).await, GREEN));
    assert_eq!(rig.chooser(1)["pickState"], Value::Null);
    rig.stop().await;
}

/// The chooser was open when the cache lost the picture, and no offer has it.
#[tokio::test]
async fn choice_is_stale_once_the_picked_picture_is_gone() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.refuse();
    rig.settled().await;
    rig.reopen(OFF, "").await;
    let open = rig.chooser(1);
    let shown = "SELECT lower(hex(p.content_hash)) FROM image p
                 JOIN artwork_display d ON d.image_id = p.id WHERE d.override_own = 1";
    let picture = rig.scratch.path().join("data/cache/pictures");
    std::fs::remove_file(picture.join(&rig.rows(shown)[0])).unwrap();
    rig.reopen(OFF, "").await;
    assert_ne!(open["tiles"], rig.chooser(1)["tiles"]);
    assert!(is_stale(rig.choose_artwork(&open, json!({"type": "none"}))));
}

/// The archive offers it for the release and for the album, and neither is downloaded.
#[tokio::test]
async fn picked_picture_that_is_offered_twice_is_chosen_once() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 0);
    rig.stop().await;
    std::fs::remove_dir_all(rig.scratch.path().join("data/cache/pictures")).unwrap();
    rig.reopen(OFF, "").await;
    assert_eq!(rig.in_force().1, [true, false, false, false]);
}

/// Its match was refused, so nothing but the choice says what it is.
#[tokio::test]
async fn pick_without_an_address_shows_from_the_cache() {
    let mut rig = choosing().await;
    let decision = rig.picks_second_as(|pick| pick.address = None);
    rig.refuse();
    rig.settled().await;
    rig.reopen(ON, "").await;
    rig.start();
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, GREEN));
    let source = rig.page(1).cover_source.unwrap();
    assert_eq!(source.credit.as_deref(), Some("Data by Tin"));
    let offers = rig.chooser(1);
    assert_eq!(
        (&offers["decisionId"], &offers["pickState"]),
        (&decision, &Value::Null)
    );
    let held = "SELECT coalesce(address, 'nowhere') FROM artwork_offer WHERE key_kind = 'picked'";
    assert_eq!(rig.rows(held), ["nowhere"]);
    rig.stop().await;
}

/// The cache has lost the picture of such a pick. The choice stands with its credit, and
/// only the listener goes back to another.
async fn stands_without_its_picture(change: impl Fn(&mut PickedPicture), key: &str, name: &str) {
    let mut rig = choosing().await;
    let decision = rig.picks_second_as(change);
    rig.refuse();
    rig.settled().await;
    rig.lose_pictures().await;
    let asked = rig.fakes.asked_archive();
    let stands = |rig: &Rig| {
        assert_eq!(rig.page(1).tile.image_id, None);
        let offers = rig.chooser(1);
        assert_eq!(offers["inForce"], "picked");
        assert_eq!(offers["pickState"], "not_there");
        assert_eq!(offers["decisionId"], decision);
        let tile = offers["tiles"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (&tile["tileId"], &tile["isChosen"]),
            (&json!("picked"), &json!(true))
        );
        let source = json!([{"key": key, "name": name, "editionUnsure": false,
            "credit": "Data by Tin", "creditUrl": "https://tin.example/about/2"}]);
        assert_eq!(tile["sources"], source);
    };
    rig.reopen(OFF, "").await;
    stands(&rig);
    rig.reopen(ON, "").await;
    rig.start();
    rig.settled().await;
    stands(&rig);
    let services = rig.core.services.providers.artwork.clone().unwrap();
    let left = plan(&rig.core, &services).unwrap();
    assert_eq!((left.picks, left.asks_at), (Vec::new(), None));
    rig.looked(1).await;
    until("over", || *rig.core.artwork().looks.count().borrow() == 0).await;
    rig.settled().await;
    stands(&rig);
    assert_eq!(rig.fakes.asked_archive(), asked);
    rig.undoes(&decision).unwrap();
    until("covered", || rig.source(1).is_some()).await;
    assert_eq!(rig.in_force().0, "automatic");
    assert!(is_near(rig.colour(1).await, BLUE));
    rig.stop().await;
}

#[tokio::test]
async fn pick_without_an_address_stands_without_its_picture() {
    let nowhere = |pick: &mut PickedPicture| pick.address = None;
    stands_without_its_picture(nowhere, "coverartarchive", "Cover Art Archive").await;
}

/// This version does not have the service, which is no switch that is off.
#[tokio::test]
async fn pick_of_an_unknown_source_stands_without_its_picture() {
    let retired = |pick: &mut PickedPicture| pick.source = "retired".to_owned();
    stands_without_its_picture(retired, "retired", "retired").await;
}

impl Rig {
    /// Has the archive say that it has the second picture no more, which is picked, once
    /// the cache has lost it, and waits until it was asked for.
    async fn lose_second(&mut self) {
        self.lose_pictures().await;
        let gone = "2-1200.jpg".to_owned();
        self.fakes.archive.reply(gone, 404, &[], "gone");
        self.reopen(ON, "").await;
        self.start();
        until("asked", || self.chooser(1)["pickState"] == "not_there").await;
        self.settled().await;
    }

    fn asked_for_second(&self) -> usize {
        let asked = self.fakes.asked_archive().into_iter();
        asked.filter(|path| path == "/2-1200.jpg").count()
    }
}

/// It is what was picked, and is offered as well.
#[tokio::test]
async fn picture_that_is_gone_is_asked_for_once_in_a_look() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.lose_second().await;
    let before = rig.asked_for_second();
    rig.looked(1).await;
    until("over", || *rig.core.artwork().looks.count().borrow() == 0).await;
    rig.stop().await;
    assert_eq!(rig.asked_for_second(), before + 1);
}

/// Only the pick is left to ask for, as its match was refused, and no key says so.
#[tokio::test]
async fn pick_that_is_tried_again_is_asked_for() {
    let mut rig = choosing().await;
    rig.picks("coverartarchive", 1);
    rig.refuse();
    rig.settled().await;
    rig.lose_second().await;
    let before = rig.asked_for_second();
    let held = rig.fakes.archive.hold("2-1200.jpg");
    assert!(rig.look(1));
    until("asked again", || rig.asked_for_second() > before).await;
    assert_eq!(rig.chooser(1)["pickState"], "asking");
    drop(held);
    rig.look_is_over(1).await;
    assert_eq!(rig.chooser(1)["pickState"], "not_there");
    rig.stop().await;
}
