//! What a listener decides about a match, through the calls and with the
//! background job running, against a fake MusicBrainz.

use ritornel_contract::{ErrorCode, ErrorReason, RpcError};

use super::*;

/// The release that the invented disc is found to be, and another that the
/// fake knows when a test gives it a reply.
const FOUND: &str = "00000000-0000-4000-8000-0000000000c1";
const OTHER: &str = "00000000-0000-4000-8000-0000000000d1";
const CHOOSE: &str = "identification.choose";
const REFUSE: &str = "identification.refuse";
const NOT_FOUND: &str = r#"{"error":"Not Found"}"#;

/// A release of this many tracks, as a lookup by its ID describes it.
fn described(id: &str, title: &str, tracks: u32) -> Value {
    let named = |id: &str, name: &str| json!({"id": id, "name": name});
    let artist = json!([{"name": "Fern Depot", "artist": named(&release_id(9), "Fern Depot")}]);
    let tracks: Vec<Value> = (1..=tracks)
        .map(|number| {
            let recording = json!({"id": release_id(10 + number), "title": "A Song",
                "relations": []});
            json!({"title": "A Song", "length": 2_000, "recording": recording})
        })
        .collect();
    json!({
        "id": id, "title": title, "disambiguation": "", "artist-credit": artist, "relations": [],
        "release-group": {"id": release_id(3), "title": title, "secondary-types": [],
            "artist-credit": artist, "relations": []},
        "media": [{"track-count": tracks.len(), "tracks": tracks}],
    })
}

fn edition_of(value: &str) -> Value {
    json!({"scheme": "musicbrainz:release", "value": value})
}

impl Rig {
    /// Sends a command, as a client on a socket does.
    async fn send(&self, number: u8, method: &str, mut params: Value) -> Result<Value, RpcError> {
        let command = CommandId::from(Id::from_bytes([0x90 + number; 16]));
        params["commandId"] = json!(command);
        let request = Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        };
        let (core, session) = (Arc::clone(&self.core), Arc::clone(&self.session));
        let answer = Core::dispatch_request_async(core, session, request).await;
        let Frame::Response(response) = answer else {
            panic!("a request gets a response");
        };
        response.outcome
    }

    /// What is listed about the only release.
    fn listed(&self) -> Value {
        let mut list = self.call("identification.list", json!({}));
        let rows = list["identifications"].as_array_mut().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows.remove(0)
    }

    /// The row of the only release, also when nothing is decided about it.
    fn row(&self) -> Value {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let id = "SELECT public_uuid FROM release";
        let id: [u8; 16] = db.query_row(id, [], |row| row.get(0)).unwrap();
        let release = ritornel_contract::ReleaseId::from(Id::from_bytes(id));
        let mut list = self.call("identification.list", json!({ "releaseId": release }));
        list["identifications"][0].take()
    }

    /// The parameters that name the only release as it is shown now, and this
    /// edition.
    fn about(&self, edition: &str) -> Value {
        let row = self.row();
        json!({"releaseId": row["releaseId"], "seen": row["seen"],
            "named": edition_of(edition)})
    }

    /// The parameters to choose this edition by for the only release, as it is
    /// shown now.
    fn choice(&self, mode: &str, edition: &str) -> Value {
        let mut params = self.about(edition);
        params["mode"] = json!(mode);
        params
    }

    /// Takes an edition as it is listed.
    async fn accept(&self, number: u8, edition: &str) -> Result<Value, RpcError> {
        self.send(number, CHOOSE, self.choice("accept", edition))
            .await
    }

    /// Has an edition looked up.
    async fn choose(&self, number: u8, edition: &str) -> Result<Value, RpcError> {
        self.send(number, CHOOSE, self.choice("look_up", edition))
            .await
    }

    async fn refuse(&self, number: u8, edition: &str) -> Result<Value, RpcError> {
        let params = self.about(edition);
        self.send(number, REFUSE, params).await
    }

    async fn undo(&self, number: u8, decision: &Value) -> Result<Value, RpcError> {
        let params = json!({"decisionId": decision["decisionId"]});
        self.send(number, "identification.undo", params).await
    }

    /// How many decisions by hand there are, undone or not.
    fn ledger(&self) -> i64 {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let count = "SELECT count(*) FROM curation_decision";
        db.query_row(count, [], |row| row.get(0)).unwrap()
    }
}

#[tokio::test]
async fn refused_album_is_not_attached_until_that_is_undone() {
    let none = json!({"releases": [], "release-count": 0, "release-offset": 0});
    let rig = Rig::started("");
    rig.fake.reply("-", 200, &none.to_string());
    rig.ended(1).await;
    let before = rig.only();
    assert_eq!(before.outcome, DecisionOutcome::Attached);
    let refusal = rig.refuse(1, FOUND).await.unwrap();
    assert_eq!(refusal["release"]["title"], ALBUM);
    assert_eq!(refusal["release"]["edition"], edition_of(FOUND));
    // The next job looks it up, and finds nothing else.
    rig.ended(2).await;
    let listed = rig.listed();
    assert_eq!(
        (&listed["outcome"], &listed["reason"]),
        (&json!("nothing"), &json!("refused"))
    );
    assert_eq!(listed["refusals"][0]["decisionId"], refusal["decisionId"]);
    assert_eq!(listed["refusals"].as_array().unwrap().len(), 1);
    assert!(listed.get("matched").is_none());

    let undone = rig.undo(2, &refusal).await.unwrap();
    assert_eq!(undone["undoesDecisionId"], refusal["decisionId"]);
    assert_ne!(undone["decisionId"], refusal["decisionId"]);
    assert_eq!(undone["title"], ALBUM);
    rig.ended(3).await;
    assert_eq!(rig.only(), before);
    assert_eq!(rig.listed()["refusals"], json!([]));
    rig.stop().await;
}

/// A release that the files name and that does not fit is not suggested again
/// once it was refused, whatever looks at it next.
#[tokio::test]
async fn refused_misfit_does_not_return() {
    let id = release_id(1);
    let mut rig = Rig::with("", |music| write_tagged(music, "Album 1", &id));
    rig.fake.release(&id, &described(&id, "Copper Hours", 3));
    rig.start();
    rig.ended(1).await;
    let listed = rig.listed();
    assert_eq!(
        (&listed["outcome"], &listed["reason"]),
        (&json!("suggested"), &json!("album"))
    );
    rig.refuse(1, &id).await.unwrap();
    rig.ended(2).await;
    rig.rescan().await;
    rig.restart(true).await;
    rig.look_again().await;
    let listed = rig.listed();
    assert_eq!(
        (&listed["outcome"], &listed["reason"]),
        (&json!("nothing"), &json!("refused"))
    );
    assert!(listed.get("matched").is_none());
    rig.stop().await;
}

/// Another release takes the place of an attached match, and no scan, job or
/// restart takes it away.
#[tokio::test]
async fn choice_outlives_the_jobs_after_it() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 3));
    let chosen = rig.choose(1, OTHER).await.unwrap();
    assert_eq!(
        (&chosen["release"]["artist"], &chosen["release"]["title"]),
        (&json!("Fern Depot"), &json!("Copper Hours"))
    );
    assert_eq!(rig.asked().len(), 2);
    write_tagged(&rig.scratch.path().join("music"), "Album 1", &release_id(1));
    rig.rescan().await;
    rig.ended(2).await;
    rig.restart(true).await;
    rig.look_again().await;
    let list = rig.call("identification.list", json!({"outcome": "chosen"}));
    let listed = &list["identifications"];
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["matched"], chosen["release"]);
    assert_eq!(listed[0]["choiceDecisionId"], chosen["decisionId"]);
    // Only the new album was asked about.
    assert_eq!(rig.asked().len(), 3);
    rig.stop().await;
}

/// The job had asked before the choice was made, and is answered after.
#[tokio::test]
async fn choice_made_during_a_lookup_stands() {
    let mut rig = Rig::started(ASK);
    rig.ended(1).await;
    // Another policy, so that it is looked up again.
    rig.crash_to("", true).await;
    let held = rig.fake.hold(DISC);
    rig.start();
    rig.asked_times(2).await;
    rig.accept(1, FOUND).await.unwrap();
    drop(held);
    rig.ended(2).await;
    assert_eq!(rig.listed()["outcome"], "chosen");
    assert_eq!(rig.read().decisions, BTreeMap::new());
    rig.stop().await;
}

/// What a job had asked before the refusal was made finds the album that was
/// refused, so it is dropped, and the release looked up again.
#[tokio::test]
async fn refusal_made_during_a_lookup_stands() {
    let none = json!({"releases": [], "release-count": 0, "release-offset": 0});
    let mut rig = Rig::started(ASK);
    rig.fake.reply("-", 200, &none.to_string());
    rig.ended(1).await;
    // Another policy, so that it is looked up again.
    rig.crash_to("", true).await;
    let held = rig.fake.hold(DISC);
    rig.start();
    rig.asked_times(2).await;
    rig.refuse(1, FOUND).await.unwrap();
    drop(held);
    rig.ended(2).await;
    let listed = rig.listed();
    assert_eq!(
        (&listed["outcome"], &listed["reason"]),
        (&json!("nothing"), &json!("refused"))
    );
    rig.stop().await;
}

/// A job that has yet to come to the release passes over it.
#[tokio::test]
async fn choice_keeps_a_running_job_from_asking() {
    let numbers = [1, 2];
    let album = |number: u32| format!("Album {number}");
    let mut rig = Rig::with(ASK, |music| {
        for number in numbers {
            write_tagged(music, &album(number), &release_id(number));
        }
    });
    for number in numbers {
        let id = release_id(number);
        rig.fake.release(&id, &described(&id, &album(number), 3));
    }
    rig.start();
    rig.ended(1).await;
    // Another policy, so that both are looked up again.
    rig.crash_to("", true).await;
    // The first commit of a run wakes the job whatever it is.
    let settings = json!({"lookups": true});
    let set = rig.send(9, "library.setSettings", settings).await;
    set.unwrap();
    let ids = numbers.map(release_id);
    let held = ids.each_ref().map(|id| rig.fake.hold(id));
    rig.start();
    rig.asked_times(3).await;
    // Whichever is asked about now, the listener decides about the other.
    let now = rig.asked().remove(2);
    let other = ids.iter().find(|id| !now.ends_with(*id)).unwrap();
    let list = rig.call("identification.list", json!({}));
    let rows = list["identifications"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["matched"]["edition"]["value"] == *other.as_str());
    let row = row.unwrap();
    let params = json!({"releaseId": row["releaseId"], "seen": row["seen"], "mode": "accept",
        "named": row["matched"]["edition"]});
    rig.send(1, CHOOSE, params).await.unwrap();
    drop(held);
    rig.ended(2).await;
    assert_eq!(rig.asked().len(), 3);
    rig.stop().await;
}

/// What is listed can be accepted with nobody to ask, and nothing else can be
/// chosen.
#[tokio::test]
async fn accepting_asks_nobody() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash_to("", false).await;
    let refused = rig.choose(1, OTHER).await.unwrap_err();
    assert_eq!(refused.data.code, ErrorCode::Unavailable);
    assert!(refused.message.contains("off"), "{}", refused.message);
    // Nor is one that is not listed looked up instead. An ID is the same in
    // capitals.
    let absent = rig.accept(1, OTHER).await.unwrap_err();
    assert_eq!(absent.data.code, ErrorCode::Invalid);
    let chosen = rig.accept(2, &FOUND.to_uppercase()).await.unwrap();
    assert_eq!(chosen["release"]["edition"], edition_of(FOUND));
    assert!(chosen.get("misfit").is_none());
    assert_eq!(rig.listed()["outcome"], "chosen");
    assert_eq!(rig.asked().len(), 1);
}

/// A release that does not fit is the listener's to choose, and the answer
/// says why. A command that is sent again is answered as before.
#[tokio::test]
async fn named_release_is_looked_up_once() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash().await;
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 5));
    let command = rig.choice("look_up", OTHER);
    let chosen = rig.send(1, CHOOSE, command.clone()).await.unwrap();
    assert_eq!(chosen["misfit"], "track_count");
    assert_eq!(rig.asked().len(), 2);
    let again = rig.send(1, CHOOSE, command).await.unwrap();
    assert_eq!(again, chosen);
    assert_eq!(rig.ledger(), 1);
    // The same ID on another command is refused, and nothing is asked.
    let reused = rig.choose(1, &release_id(5)).await.unwrap_err();
    assert_eq!(reused.data.code, ErrorCode::IdempotencyMismatch);
    let reused = rig.refuse(1, OTHER).await.unwrap_err();
    assert_eq!(reused.data.code, ErrorCode::IdempotencyMismatch);
    assert_eq!((rig.asked().len(), rig.ledger()), (2, 1));
}

/// Two of one command at once make one request and one decision.
#[tokio::test]
async fn command_sent_twice_at_once_is_carried_out_once() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash().await;
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 3));
    let held = rig.fake.hold(OTHER);
    let answered = async {
        rig.asked_times(2).await;
        drop(held);
    };
    let (first, second, ()) = tokio::join!(rig.choose(1, OTHER), rig.choose(1, OTHER), answered);
    assert_eq!(first.unwrap(), second.unwrap());
    assert_eq!((rig.asked().len(), rig.ledger()), (2, 1));
}

/// A release that the service joined to another goes by its new ID.
#[tokio::test]
async fn merged_release_is_chosen_as_what_it_became() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash().await;
    let old = release_id(5);
    rig.fake.merge(&old, OTHER);
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 3));
    let chosen = rig.choose(1, &old).await.unwrap();
    assert_eq!(chosen["release"]["edition"], edition_of(OTHER));
    assert_eq!(rig.listed()["matched"], chosen["release"]);
}

#[tokio::test]
async fn what_cannot_be_decided_is_refused_and_writes_nothing() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash().await;
    rig.fake.reply(OTHER, 404, NOT_FOUND);
    rig.fake.reply(&release_id(5), 400, "bad");
    for (edition, code) in [
        (OTHER, ErrorCode::NotFound),
        (&release_id(5), ErrorCode::Unavailable),
        ("Tin Weather", ErrorCode::Invalid),
    ] {
        let refused = rig.choose(1, edition).await.unwrap_err();
        assert_eq!(refused.data.code, code, "{edition}");
    }
    let mut discogs = rig.about("1");
    discogs["mode"] = json!("look_up");
    discogs["named"]["scheme"] = json!("discogs:release");
    let refused = rig.send(1, CHOOSE, discogs).await;
    assert_eq!(refused.unwrap_err().data.code, ErrorCode::Invalid);
    // The right ID in another service's scheme is another release.
    let mut discogs = rig.about(FOUND);
    discogs["named"]["scheme"] = json!("discogs:release");
    let absent = rig.send(1, REFUSE, discogs).await;
    assert_eq!(absent.unwrap_err().data.code, ErrorCode::Invalid);
    let absent = rig.refuse(1, OTHER).await.unwrap_err();
    assert_eq!(absent.data.code, ErrorCode::Invalid);
    // Each names the row that it is about, by the value that came with it.
    for (method, mode) in [(CHOOSE, "look_up"), (CHOOSE, "accept"), (REFUSE, "")] {
        let mut params = rig.choice(mode, FOUND);
        if method == REFUSE {
            params.as_object_mut().unwrap().remove("mode");
        }
        for (seen, code) in [
            (json!("0123"), ErrorCode::PlanStale),
            (json!(""), ErrorCode::PlanStale),
            (Value::Null, ErrorCode::Invalid),
        ] {
            params["seen"] = seen;
            let refused = rig.send(1, method, params.clone()).await.unwrap_err();
            assert_eq!(refused.data.code, code, "{params}");
        }
        params.as_object_mut().unwrap().remove("seen");
        let refused = rig.send(1, method, params).await.unwrap_err();
        assert_eq!(refused.data.code, ErrorCode::Invalid);
    }
    let nobody = ritornel_contract::DecisionId::from(Id::from_bytes([9; 16]));
    let nobody = json!({"decisionId": nobody});
    let refused = rig.undo(1, &nobody).await.unwrap_err();
    assert_eq!(refused.data.code, ErrorCode::NotFound);
    assert_eq!(rig.ledger(), 0);
    assert_eq!(rig.only().outcome, DecisionOutcome::Attached);
    // None of these took the command's ID.
    rig.refuse(1, FOUND).await.unwrap();
}

/// A command that was carried out is answered as it was, whatever has become
/// of the lookups, of the choice and of the edition since.
#[tokio::test]
async fn repeated_lookup_is_answered_from_its_receipt() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash().await;
    let old = release_id(5);
    rig.fake.merge(&old, OTHER);
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 3));
    let command = rig.choice("look_up", &old);
    let chosen = rig.send(1, CHOOSE, command.clone()).await.unwrap();
    rig.refuse(2, OTHER).await.unwrap();
    rig.crash_to("", false).await;
    let asked = rig.asked().len();
    assert_eq!(rig.send(1, CHOOSE, command).await.unwrap(), chosen);
    // The edition that it became is another command, and so is accepting it.
    let mismatch = ErrorCode::IdempotencyMismatch;
    for reused in [rig.choose(1, OTHER).await, rig.accept(1, &old).await] {
        assert_eq!(reused.unwrap_err().data.code, mismatch);
    }
    let reused = rig.refuse(2, &old).await.unwrap_err();
    assert_eq!(reused.data.code, mismatch);
    let reused = rig.undo(2, &chosen).await.unwrap_err();
    assert_eq!(reused.data.code, mismatch);
    assert_eq!(rig.asked().len(), asked);
}

/// Accepting what is chosen is an error, which keeps nothing: neither the
/// command again nor another of its ID is taken for done.
#[tokio::test]
async fn choice_that_stands_cannot_be_made_again() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash_to("", false).await;
    let chosen = rig.accept(1, FOUND).await.unwrap();
    let again = rig.choice("accept", FOUND);
    let refused = rig.send(2, CHOOSE, again.clone()).await.unwrap_err();
    assert_eq!(refused.data.code, ErrorCode::Conflict);
    assert_eq!(refused.reason(), Some(ErrorReason::AlreadyChosen));
    assert_eq!(rig.ledger(), 1);
    // Sent again once the choice is undone, it makes no other choice, and nor
    // does it after a restart.
    rig.undo(3, &chosen).await.unwrap();
    for _ in 0..2 {
        let late = rig.send(2, CHOOSE, again.clone()).await.unwrap_err();
        assert_eq!(late.data.code, ErrorCode::PlanStale);
        assert_eq!(rig.ledger(), 2);
        rig.crash_to("", false).await;
    }
}

/// The ID of a command that was carried out is not free for another, before
/// and after a restart.
#[tokio::test]
async fn id_of_a_choice_is_no_refusals() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash_to("", false).await;
    let command = rig.choice("accept", FOUND);
    let chosen = rig.send(1, CHOOSE, command.clone()).await.unwrap();
    for _ in 0..2 {
        let reused = rig.refuse(1, FOUND).await.unwrap_err();
        assert_eq!(reused.data.code, ErrorCode::IdempotencyMismatch);
        assert_eq!(rig.send(1, CHOOSE, command.clone()).await.unwrap(), chosen);
        rig.crash_to("", false).await;
    }
    rig.undo(2, &chosen).await.unwrap();
    // It is answered as it was, and chooses nothing.
    assert_eq!(rig.send(1, CHOOSE, command).await.unwrap(), chosen);
    assert_eq!(
        (rig.ledger(), rig.row()["outcome"].clone()),
        (2, json!("pending"))
    );
}

/// The hub asks nothing about an album that misses a track, and the listener
/// can still say which it is.
#[tokio::test]
async fn album_with_a_missing_track_is_left_to_the_listener() {
    let rig = Rig::started("");
    rig.ended(1).await;
    let before = rig.row()["matched"].clone();
    std::fs::remove_file(rig.folder().join("03 Track.aiff")).unwrap();
    rig.rescan().await;
    rig.look_again().await;
    let row = rig.row();
    assert_eq!(row["matched"], before);
    assert_eq!(row["release"]["trackCount"], 3);
    assert_eq!(row["release"]["missingTrackCount"], 1);
    assert_eq!((rig.jobs().len(), rig.asked().len()), (1, 1));
    // One that is named is compared with the files that are there.
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 3));
    let chosen = rig.choose(1, OTHER).await.unwrap();
    assert_eq!(chosen["misfit"], "track_count");
    // Without a decision it is not looked up either.
    rig.undo(2, &chosen).await.unwrap();
    rig.look_again().await;
    assert_eq!((rig.jobs().len(), rig.asked().len()), (1, 2));
    rig.stop().await;
}

/// The comparison would be with files that the release has no more.
#[tokio::test]
async fn files_that_move_during_a_lookup_spoil_it() {
    let rig = Rig::started("");
    rig.ended(1).await;
    rig.fake
        .release(OTHER, &described(OTHER, "Copper Hours", 3));
    let held = rig.fake.hold(OTHER);
    let moved = async {
        rig.asked_times(2).await;
        std::fs::remove_file(rig.folder().join("03 Track.aiff")).unwrap();
        rig.rescan().await;
        drop(held);
    };
    let (chosen, ()) = tokio::join!(rig.choose(1, OTHER), moved);
    assert_eq!(chosen.unwrap_err().data.code, ErrorCode::PlanStale);
    assert_eq!(rig.ledger(), 0);
    rig.stop().await;
}

impl Rig {
    /// What the `library` events since the last look say has changed.
    fn told(&self) -> Vec<Value> {
        let events = self.session.drain().into_iter().filter_map(|frame| {
            let Frame::Notification(event) = frame else {
                return None;
            };
            event.params.filter(|event| event["topic"] == "library")
        });
        events.map(|event| event["changed"].clone()).collect()
    }
}

/// Each decision is told by a word of its own, which no list of the library
/// needs to be read again for.
#[tokio::test]
async fn clients_are_told_of_each_decision() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.crash().await;
    rig.session.subscribe(&[ritornel_contract::Topic::Library]);
    let command = rig.choice("accept", FOUND);
    let chosen = rig.send(1, CHOOSE, command.clone()).await.unwrap();
    assert_eq!(rig.told(), [json!(["identification"])]);
    // A command that is sent again changes nothing.
    rig.send(1, CHOOSE, command).await.unwrap();
    assert_eq!(rig.told(), [] as [Value; 0]);
    rig.undo(3, &chosen).await.unwrap();
    assert_eq!(rig.told(), [json!(["identification"])]);
}

/// So is what the background finds and takes back, once for each write.
#[tokio::test]
async fn clients_are_told_what_the_background_changes() {
    let mut rig = Rig::new("");
    rig.session.subscribe(&[ritornel_contract::Topic::Library]);
    rig.start();
    rig.ended(1).await;
    assert_eq!(rig.told(), [json!(["identification"])]);
    // A look that finds nothing to change says nothing.
    rig.look_again().await;
    assert_eq!(rig.told(), [] as [Value; 0]);
    // Offline, the check demotes and withdraws.
    rig.restart(false).await;
    rig.session.subscribe(&[ritornel_contract::Topic::Library]);
    for (overrides, left) in [("toc.min_files = 4", 1), ("disc_id.on = false", 0)] {
        rig.crash_to(overrides, false).await;
        rig.session.subscribe(&[ritornel_contract::Topic::Library]);
        rig.start();
        until("told", || rig.told() == [json!(["identification"])]).await;
        assert_eq!(rig.stored().len(), left, "{overrides}");
    }
    rig.stop().await;
}

/// A page of a hundred rows is far from the most that a message may hold:
/// about 75 KB as they are here, and 196 KB with long titles and two refusals
/// each. When each is a tie of ten as well they come to 635 KB, and the page
/// ends before that.
#[tokio::test]
async fn page_of_a_hundred_rows_is_light() {
    let rig = decided_four().await;
    let list = rig.call("identification.list", json!({}));
    let rows = list["identifications"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["outcome"] == "attached")
        .unwrap();
    // As long as real titles are, with a cover, and with two refusals.
    let mut heavy = row.clone();
    heavy["release"]["imageId"] = heavy["releaseId"].clone();
    let title = "A Long Title of an Album (Expanded Anniversary Edition)";
    for place in ["release", "matched"] {
        heavy[place]["title"] = json!(title);
        heavy[place]["artist"] = json!("Moss Arcade & The Fern Depot Orchestra");
    }
    let release = heavy["matched"].clone();
    let refusal = json!({"decisionId": heavy["releaseId"], "release": release});
    heavy["refusals"] = json!([refusal, refusal]);
    let mut tie = heavy.clone();
    tie["tied"] = json!(vec![release; 10]);
    let hundred = |row: &Value| row.to_string().len() * 100;
    let sizes = [row, &heavy, &tie].map(hundred);
    let most = ritornel_contract::MAX_MESSAGE_BYTES;
    assert!(sizes[1] < most / 4 && sizes[2] < most, "{sizes:?}");
    rig.stop().await;
}

/// It leaves both counts in the same read, though the task has yet to check the
/// library again.
#[tokio::test]
async fn chosen_release_is_neither_undecided_nor_outstanding() {
    let rig = Rig::new("");
    let policy = policy("");
    let checked = rig
        .core
        .with_library(|_, library| check_library(&rig.core, library, &policy).unwrap());
    assert_eq!(checked.flatten().unwrap().1.len(), 1);
    let stage = || super::status::status(&rig)["identification"].clone();
    assert_eq!(
        (&stage()["undecided"], &stage()["outstanding"]),
        (&json!(1), &json!(1))
    );
    rig.fake.release(OTHER, &described(OTHER, ALBUM, 3));
    rig.choose(1, OTHER).await.unwrap();
    let stage = stage();
    assert_eq!(
        (&stage["undecided"], &stage["outstanding"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(
        stage["decisions"],
        json!([{"outcome": "chosen", "count": 1}])
    );
}

/// No task looks at the library then, and the counts change all the same.
#[tokio::test]
async fn choice_is_told_with_lookups_off() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    rig.restart(false).await;
    rig.session.subscribe(&[ritornel_contract::Topic::Lookups]);
    let hints = tokio::spawn(crate::lookup_hints::run(Arc::clone(&rig.core)));
    rig.accept(1, FOUND).await.unwrap();
    until("told", || super::status::told(&rig.session)).await;
    let stage = super::status::status(&rig)["identification"].clone();
    assert_eq!(
        stage["decisions"],
        json!([{"outcome": "chosen", "count": 1}])
    );
    rig.stop().await;
    hints.await.unwrap();
}
