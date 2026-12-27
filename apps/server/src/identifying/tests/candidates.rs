//! The calls that a listener picks an album by, through the dispatcher, against a
//! fake MusicBrainz.

use ritornel_contract::{CommandId, ErrorCode, ErrorReason, RpcError};

use super::*;
use crate::crediting::note_answer;

const COMPARE: &str = "identification.compare";
const SEARCH: &str = "identification.search";
const EDITIONS: &str = "identification.editions";
/// The release group of the invented disc.
const GROUP: &str = "00000000-0000-4000-8000-0000000000b1";

impl Rig {
    /// Asks as a client on a socket does.
    async fn ask(&self, method: &str, params: Value) -> Result<Value, RpcError> {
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

    /// The only release.
    fn release(&self) -> Value {
        let id = self.read().releases[0].0;
        json!(ReleaseId::from(id))
    }

    /// The parameters to list the editions of the release group `id`.
    fn of_group(&self, id: &str) -> Value {
        let album = json!({"scheme": "musicbrainz:release-group", "value": id});
        json!({"releaseId": self.release(), "album": album})
    }
}

/// The editions of the invented disc's album, as a list of releases has them.
fn listed() -> Value {
    let mut releases = fitting_reply()["releases"].take();
    for release in releases.as_array_mut().unwrap() {
        for medium in release["media"].as_array_mut().unwrap() {
            medium.as_object_mut().unwrap().remove("discs");
        }
    }
    let count = releases.as_array().unwrap().len();
    json!({"release-count": count, "release-offset": 0, "releases": releases})
}

/// The same as a search has them.
fn found() -> Value {
    let mut listed = listed();
    for release in listed["releases"].as_array_mut().unwrap() {
        let group = release["release-group"].as_object_mut().unwrap();
        group.remove("secondary-types");
        group.remove("artist-credit");
        group.insert("primary-type".to_owned(), json!("Album"));
        for medium in release["media"].as_array_mut().unwrap() {
            medium.as_object_mut().unwrap().remove("tracks");
        }
    }
    listed
}

#[tokio::test]
async fn match_is_compared_while_lookups_are_off() {
    let mut rig = Rig::started("");
    rig.ended(1).await;
    let asked = rig.asked().len();
    rig.restart(false).await;
    let compared = rig.ask(COMPARE, json!({"releaseId": rig.release()})).await;
    let compared = compared.unwrap();
    assert_eq!(compared["more"], 0);
    let row = rig.call("identification.list", json!({}))["identifications"][0].take();
    assert_eq!(compared["step"], row["step"]);
    assert_eq!(compared.get("reason"), row.get("reason"));
    assert_eq!(compared["localHasDiscLayout"], true);
    assert_eq!(compared["localArtist"], row["matched"]["artist"]);
    let comparisons = compared["comparisons"].as_array().unwrap();
    let [one] = &comparisons[..] else {
        panic!("{compared}");
    };
    assert_eq!((&one["pressings"], one.get("misfit")), (&json!(1), None));
    let rows = one["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (row, number) in rows.iter().zip(1..) {
        assert_eq!(
            (&row["local"]["number"], &row["candidate"]["number"]),
            (&json!(number), &json!(number))
        );
        assert_eq!(
            (&row["titleDiffers"], &row["lengthDiffers"]),
            (&json!(false), &json!(false))
        );
    }
    assert_eq!(rig.asked().len(), asked);
    rig.stop().await;
}

/// What a search finds leads to the editions, and one of those can be chosen.
#[tokio::test]
async fn album_is_picked_in_two_stages() {
    let rig = Rig::new("");
    rig.fake.search(&found());
    rig.fake.album(GROUP, &listed());
    let release = json!({"releaseId": rig.release()});
    let albums = rig.ask(SEARCH, release).await.unwrap()["albums"].take();
    let first = &albums[0];
    assert_eq!(first["album"]["value"], GROUP);
    assert_eq!(
        (&first["title"], &first["kinds"]),
        (&json!(ALBUM), &json!(["Album"]))
    );
    let params = json!({"releaseId": rig.release(), "album": first["album"]});
    let editions = rig.ask(EDITIONS, params).await.unwrap();
    let best = &editions["comparisons"][0];
    assert_eq!(best.get("misfit"), None);
    assert_eq!(best["rows"].as_array().unwrap().len(), 3);
    assert_eq!(rig.asked(), ["release", "release"]);
    // Nothing is kept of either.
    assert!(rig.stored().is_empty());
}

/// The page that MusicBrainz ends early leads to the next, by what the answer says.
#[tokio::test]
async fn editions_are_read_to_the_last_page() {
    let rig = Rig::new("");
    let one = listed()["releases"][0].take();
    let page = |offset: u32, editions: u32| {
        let releases = (offset..offset + editions).map(|number| {
            let mut release = one.clone();
            release["id"] = json!(release_id(number));
            release["media"][0]["tracks"][0]["title"] = json!(format!("Reel {number}"));
            release
        });
        let releases: Vec<Value> = releases.collect();
        json!({"release-count": 20, "release-offset": offset, "releases": releases})
    };
    let pages = [(0, 7), (7, 13)];
    for (offset, editions) in pages {
        rig.fake.album_page(GROUP, offset, &page(offset, editions));
    }
    let mut params = rig.of_group(GROUP);
    for (_, editions) in pages {
        let answer = rig.ask(EDITIONS, params.clone()).await.unwrap();
        let comparisons = answer["comparisons"].as_array().unwrap();
        assert_eq!(comparisons.len(), editions as usize);
        let next = answer.get("nextOffset").cloned();
        let expected = (editions == 7).then(|| (json!(7), json!(13)));
        let more = next.clone().map(|next| (next, answer["more"].clone()));
        assert_eq!(more, expected);
        params["offset"] = next.unwrap_or_default();
    }
    assert_eq!(rig.asked(), ["release", "release"]);
    // Nothing is asked for a place that there cannot be.
    params["offset"] = json!(-1);
    let refused = rig.ask(EDITIONS, params).await.unwrap_err();
    assert_eq!(refused.kind(), ErrorCode::Invalid, "{refused}");
    assert_eq!(rig.asked().len(), 2);
}

#[tokio::test]
async fn undecided_release_is_listed_where_it_is_asked_for() {
    let rig = Rig::new("");
    let list = |params| rig.call("identification.list", params)["identifications"].take();
    assert_eq!(list(json!({})), json!([]));
    let pending = list(json!({"outcome": "pending"}));
    assert_eq!(pending[0]["releaseId"], rig.release());
    assert_eq!(
        (&pending[0]["outcome"], &pending[0]["state"]),
        (&json!("pending"), &json!("looking"))
    );
    assert_eq!(pending[0]["release"]["title"], ALBUM);
    assert_eq!(pending[0].get("matched"), None);
    assert_eq!(pending.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn search_is_for_what_the_listener_names() {
    let rig = Rig::new("");
    let params = json!({"releaseId": rig.release(), "artist": "", "title": "Copper \"Hours\""});
    let none = rig.ask(SEARCH, params).await.unwrap();
    assert_eq!(none, json!({"albums": []}));
    let path = rig.fake.seen().pop().unwrap().path;
    let query = "query=release%3A%22Copper+%5C%22Hours%5C%22%22&";
    assert!(path.contains(query), "{path}");
}

#[tokio::test]
async fn call_that_cannot_be_answered_asks_nobody() {
    let rig = Rig::new("");
    let unknown = json!(ReleaseId::from(Id::from_bytes([9; 16])));
    for (method, mut params) in [
        (COMPARE, json!({"releaseId": null})),
        (SEARCH, json!({"releaseId": null})),
        (EDITIONS, rig.of_group(GROUP)),
    ] {
        params["releaseId"] = unknown.clone();
        let refused = rig.ask(method, params).await.unwrap_err();
        assert_eq!(refused.kind(), ErrorCode::NotFound, "{method}");
        assert_eq!(refused.message, "no such release", "{method}");
    }
    let release = rig.release();
    let mut wrong_scheme = rig.of_group(GROUP);
    wrong_scheme["album"]["scheme"] = json!("musicbrainz:release");
    let long = "a".repeat(201);
    for (method, params) in [
        (
            SEARCH,
            json!({"releaseId": release, "artist": " ", "title": ""}),
        ),
        (SEARCH, json!({"releaseId": release, "title": long})),
        (EDITIONS, wrong_scheme),
        (EDITIONS, rig.of_group("../x")),
    ] {
        let refused = rig.ask(method, params).await.unwrap_err();
        assert_eq!(refused.kind(), ErrorCode::Invalid, "{refused}");
    }
    assert!(rig.asked().is_empty());
}

#[tokio::test]
async fn album_that_musicbrainz_does_not_have_is_not_found() {
    let rig = Rig::new("");
    rig.fake.album(GROUP, &listed());
    let refused = rig.ask(EDITIONS, rig.of_group(&release_id(8))).await;
    assert_eq!(refused.unwrap_err().kind(), ErrorCode::NotFound);
    // Its ID is compared as MusicBrainz writes it.
    let capitals = rig.of_group(&GROUP.to_ascii_uppercase());
    rig.ask(EDITIONS, capitals).await.unwrap();
}

#[tokio::test]
async fn nothing_is_asked_while_lookups_are_off() {
    let mut rig = Rig::new("");
    rig.start();
    rig.ended(1).await;
    let asked = rig.asked().len();
    rig.restart(false).await;
    for (method, params, why) in [
        (SEARCH, json!({"releaseId": rig.release()}), "searched for"),
        (EDITIONS, rig.of_group(GROUP), "editions"),
    ] {
        let refused = rig.ask(method, params).await.unwrap_err();
        assert!(refused.message.contains(why), "{refused}");
        assert_eq!(refused.kind(), ErrorCode::Unavailable, "{method}");
        assert_eq!(refused.reason(), Some(ErrorReason::LookupsOff), "{method}");
    }
    assert_eq!(rig.asked().len(), asked);
    rig.stop().await;
}

/// The fake's client rests for as long as it is told, and a listener waits for
/// twenty seconds at most.
#[tokio::test]
async fn busy_service_says_when_to_ask_again() {
    let rig = Rig::new("");
    let global = [("Retry-After", "120"), ("X-RateLimit-Zone", "global")];
    rig.fake.refuse_search(503, &global);
    let release = json!({"releaseId": rig.release()});
    let busy = rig.ask(SEARCH, release).await.unwrap_err();
    assert_eq!(busy.kind(), ErrorCode::Unavailable);
    assert_eq!(busy.reason(), Some(ErrorReason::Busy));
    let wait = busy.data.details["retryAfterMs"].as_u64().unwrap();
    assert!((1..=120_000).contains(&wait), "{wait}");
    // The background waits for the same rest, and a listener's call does not wait
    // that out.
    let editions = rig.ask(EDITIONS, rig.of_group(GROUP)).await.unwrap_err();
    let mut list = rig.call("identification.list", json!({"releaseId": rig.release()}));
    let row = list["identifications"][0].take();
    let choose = rig.ask(
        "identification.choose",
        json!({"commandId": CommandId::from(Id::from_bytes([0x90; 16])), "mode": "look_up",
            "releaseId": row["releaseId"], "seen": row["seen"],
            "named": {"scheme": "musicbrainz:release", "value": release_id(1)}}),
    );
    for refused in [editions, choose.await.unwrap_err()] {
        assert_eq!(refused.kind(), ErrorCode::Unavailable);
        assert_eq!(refused.reason(), Some(ErrorReason::Busy));
        assert!(refused.data.details["retryAfterMs"].as_u64().is_some());
    }
    assert_eq!(rig.asked().len(), 1);
}

#[tokio::test]
async fn search_cooldown_leaves_editions_available() {
    let mut rig = Rig::new("");
    rig.fake.album(GROUP, &listed());
    let search = [("Retry-After", "120"), ("X-RateLimit-Zone", "search")];
    rig.fake.refuse_search(503, &search);
    for pass in 0..3 {
        if pass == 2 {
            rig.crash().await;
        }
        let params = json!({"releaseId": rig.release()});
        let busy = rig.ask(SEARCH, params).await.unwrap_err();
        assert_eq!(busy.reason(), Some(ErrorReason::Busy));
        let wait = busy.data.details["retryAfterMs"].as_u64().unwrap();
        assert!((1..=120_000).contains(&wait), "{wait}");
    }
    assert_eq!(rig.asked().len(), 1);
    let editions = rig.ask(EDITIONS, rig.of_group(GROUP)).await.unwrap();
    assert!(!editions["comparisons"].as_array().unwrap().is_empty());
}

/// The background job's search, as the policy ships it.
#[tokio::test]
async fn album_without_a_log_is_suggested_by_its_name() {
    let mut rig = Rig::with("search.on = true", |music| {
        let folder = music.join(ALBUM);
        write_disc_as(&folder, ALBUM);
        std::fs::remove_file(folder.join(format!("{ALBUM}.log"))).unwrap();
    });
    rig.fake.search(&found());
    rig.fake.album(GROUP, &listed());
    rig.start();
    rig.ended(1).await;
    let decision = rig.only();
    assert_eq!(decision.outcome, DecisionOutcome::Suggested);
    assert_eq!(decision.step.as_deref(), Some("search"));
    let list = rig.call("identification.list", json!({}));
    assert_eq!(list["identifications"][0]["state"], "review");
    let filter = json!({"version": 1, "where": {"type": "match", "state": "review"}});
    let page = rig.call("albums.list", json!({ "filter": filter }));
    assert_eq!(page["total"], 1);
    rig.stop().await;
}

/// While the hub is yet to look, an album is looked for, and with lookups off
/// it is not.
#[tokio::test]
async fn list_goes_by_whether_the_hub_looks() {
    let mut rig = Rig::new("");
    for (state, lookups) in [("looking", true), ("unmatched", false)] {
        let filter = json!({"version": 1, "where": {"type": "match", "state": state}});
        let page = rig.call("albums.list", json!({ "filter": filter }));
        assert_eq!(page["total"], 1, "{state}, {lookups}");
        let album = page["items"][0]["ref"].clone();
        let credits = rig.call("albums.credits", json!({ "ref": album }));
        assert_eq!(credits["identification"]["state"], state);
        rig.crash_to("", false).await;
    }
}

#[tokio::test]
async fn cancelled_pass_keeps_its_hour_after_a_deferred_search() {
    for is_cooling_before in [true, false] {
        cancel_after_a_deferred_search(is_cooling_before).await;
    }
}

/// The search is refused for a listener before the job starts, or for the job itself.
async fn cancel_after_a_deferred_search(is_cooling_before: bool) {
    let mut rig = Rig::with("search.on = true", |music| {
        write_untagged(music, &["Tin Weather"]);
        write_all_tagged(music, 1);
    });
    // Start with the untagged album, whichever order the scan assigned.
    let albums = rig.read().releases;
    let tagged = albums
        .iter()
        .find(|(_, e)| e.identifiers.iter().any(|of| !of.is_empty()))
        .unwrap();
    *lock(&rig.core.identifying().last_attempted) = Some(tagged.0);
    rig.fake.refuse_search(429, &[("Retry-After", "120")]);
    if is_cooling_before {
        let release = json!({"releaseId": rig.release()});
        rig.ask(SEARCH, release).await.unwrap_err();
    }
    let held = rig.fake.hold(&release_id(1));
    rig.start();
    rig.asked_times(2).await;
    assert_eq!(rig.asked()[0], "release", "the search is refused first");
    rig.cancel_job();
    assert_eq!(rig.ended(1).await[0].state, JobState::Canceled);
    drop(held);
    let Doing::WaitingUntil(at) = rig.core.identifying().handover.doing() else {
        panic!("no retry after cancellation");
    };
    assert!(at > Instant::now() + Duration::from_secs(3500));
    rig.pass_time(Duration::from_secs(121)).await;
    assert_eq!(rig.asked().len(), 2);
    rig.stop().await;
}

/// A cooldown puts off new work, and says nothing of what waits for its hour already.
#[tokio::test]
async fn cooldown_does_not_shorten_the_hold_of_what_is_left() {
    let rig = Rig::new("");
    let policy = policy("");
    let until = Instant::now() + Duration::from_secs(120);
    lock(&rig.core.crediting().trouble)
        .provider
        .insert("musicbrainz", until);
    let work = |left: &BTreeMap<Id, Left>| {
        let found = look(&rig.core, &policy, None, left, false).unwrap();
        found.unwrap().1
    };
    let mut left = BTreeMap::new();
    assert_eq!(work(&left), Work::Blocked(Some(until)));
    for (release, evidence) in rig.read().releases {
        let evidence = evidence.hashes().unwrap();
        left.insert(
            release,
            super::Left {
                evidence,
                tried: true,
            },
        );
    }
    assert_eq!(work(&left), Work::Left);
    assert!(rig.jobs().is_empty());
}

#[tokio::test]
async fn provider_cooldown_leaves_identification_pending_until_reset() {
    let mut rig = Rig::new("");
    rig.fake
        .refuse_once(DISC, 0, 429, &[("Retry-After", "120")]);
    rig.start();
    let jobs = rig.ended(1).await;
    assert_eq!((jobs[0].state, jobs[0].failed), (JobState::Succeeded, 0));
    assert_eq!(rig.asked().len(), 1);
    rig.pass_time(Duration::from_secs(121)).await;
    until("identified after reset", || !rig.stored().is_empty()).await;
    rig.stop().await;
}

/// Albums that only a search by their names can identify.
fn write_untagged(music: &Path, albums: &[&str]) {
    for (seed, album) in (10..).step_by(10).zip(albums) {
        let folder = music.join(album);
        std::fs::create_dir_all(&folder).unwrap();
        for n in 1..=3 {
            let number = n.to_string();
            let tags = [
                ("TALB", *album),
                ("TPE1", "Moss Arcade"),
                ("TIT2", "A Song"),
                ("TRCK", &number),
            ];
            let file = aiff(75, seed + n, &tags);
            std::fs::write(folder.join(format!("{number}.aiff")), file).unwrap();
        }
    }
}

/// The album whose own search is refused waits as long as MusicBrainz asks, each time,
/// and not for the hour of a failure.
#[tokio::test]
async fn refused_search_waits_for_its_own_deadline() {
    let mut rig = Rig::with("search.on = true", |music| {
        write_untagged(music, &["Tin Weather"]);
    });
    let search = [("Retry-After", "120"), ("X-RateLimit-Zone", "search")];
    rig.fake.refuse_search(429, &search);
    rig.start();
    for times in 1..=3 {
        // The next one too, but for the last.
        if times < 3 {
            rig.asked_times(times).await;
            rig.fake.refuse_search(429, &search);
        }
        rig.asked_times(times).await;
        let jobs = rig.ended(1).await;
        assert_eq!((jobs[0].state, jobs[0].failed), (JobState::Succeeded, 0));
        let doing = || rig.core.identifying().handover.doing();
        until("waited", || matches!(doing(), Doing::WaitingUntil(_))).await;
        let Doing::WaitingUntil(at) = doing() else {
            panic!("no retry after the cooldown");
        };
        let wait = at.saturating_duration_since(Instant::now());
        assert!(wait > Duration::from_secs(60) && wait <= Duration::from_secs(121));
        assert_eq!(rig.asked().len(), times);
        rig.pass_time(Duration::from_secs(121)).await;
    }
    until("searched and decided", || !rig.stored().is_empty()).await;
    assert_eq!(rig.jobs().len(), 1);
    rig.stop().await;
}

/// The refusal that begins a cooldown is the fifth lookup in a row without an answer,
/// or comes as the operator pauses MusicBrainz. Either goes before the cooldown.
#[tokio::test]
async fn outage_and_pause_go_before_a_cooldown() {
    for is_paused in [false, true] {
        let mut rig = Rig::with("", |music| write_all_tagged(music, 2));
        for number in 1..=2 {
            let headers = [("Retry-After", "120")];
            rig.fake.refuse_once(&release_id(number), 0, 429, &headers);
        }
        let held = [1, 2].map(|number| rig.fake.hold(&release_id(number)));
        if !is_paused {
            let failed = ritornel_source::Error::source("MusicBrainz failed");
            for _ in 0..4 {
                note_answer(&rig.core, "musicbrainz", false, Some(&failed));
            }
        }
        rig.start();
        rig.asked_times(1).await;
        let pause = |on| {
            let paused = rig
                .core
                .with_stores(|stores| stores.server().pause_provider(Some("musicbrainz"), on));
            paused.unwrap().unwrap();
        };
        pause(is_paused);
        drop(held);
        let jobs = rig.ended(1).await;
        assert_eq!((jobs[0].state, jobs[0].failed), (JobState::Failed, 0));
        let why = jobs[0].error.clone().unwrap();
        assert_eq!(why.contains("429"), !is_paused, "{why}");
        let doing = || rig.core.identifying().handover.doing();
        until("waited", || matches!(doing(), Doing::WaitingUntil(_))).await;
        let Doing::WaitingUntil(at) = doing() else {
            panic!("no retry after the outage");
        };
        assert!(at > Instant::now() + Duration::from_secs(3500));
        rig.pass_time(Duration::from_secs(121)).await;
        assert_eq!(rig.asked().len(), 1);
        pause(false);
        rig.pass_time(RETRY_AFTER).await;
        rig.asked_times(2).await;
        rig.stop().await;
    }
}

#[tokio::test]
async fn cooled_search_leaves_unasked_albums_pending() {
    let mut rig = Rig::with("search.on = true", |music| {
        write_untagged(music, &["Tin Weather", "Paper Tides"]);
    });
    assert_eq!(rig.read().releases.len(), 2);
    rig.fake.refuse_search(429, &[("Retry-After", "120")]);
    rig.start();
    let jobs = rig.ended(1).await;
    assert_eq!(rig.asked().len(), 1);
    assert_eq!((jobs[0].state, jobs[0].failed), (JobState::Succeeded, 0));
    assert!(rig.stored().is_empty());
    rig.pass_time(Duration::from_secs(121)).await;
    until("search resumed", || !rig.stored().is_empty()).await;
    rig.stop().await;
}
