use std::path::Path;
use std::sync::Arc;

use ritornel_contract::{CommandId, Frame, Request, RequestId, Topic};
use ritornel_discogs::fake::FakeDiscogs;
use ritornel_engine::Id;
use ritornel_musicbrainz::fake::FakeMusicBrainz;
use serde_json::{Value, json};

use super::super::{Core, CoreServices};
use crate::identifying::tests::policy;
use crate::providers::Providers;
use crate::session::{Session, SessionGrant};
use crate::testing::{Scratch, core_with, env};
use crate::{Lookups, Origin, Origins, Run};

struct Hub {
    core: Arc<Core>,
    session: Arc<Session>,
    /// Where the credentials of its providers are.
    dir: Scratch,
    commands: std::cell::Cell<u8>,
    _scratch: Scratch,
}

/// A run that asks fakes, as this much of its settings has it.
fn run(musicbrainz: &FakeMusicBrainz) -> Run {
    let server = crate::MusicBrainzServer::new(Some(&musicbrainz.base_url()), Some(0));
    Run {
        musicbrainz: server.unwrap(),
        lookups: Lookups {
            enabled: true,
            ..Lookups::default()
        },
        ..Run::default()
    }
}

fn found(run: &mut Run, variables: &[(&str, &str)], dir: &Path) {
    let env = env(variables);
    let text = |name: &str| env(name).and_then(|value| value.into_string().ok());
    run.discogs = run.discogs.found(text, dir);
    run.artist_keys = crate::ArtistKeys::find(text, dir);
    run.credential_variables = crate::CredentialVariables::read(&env);
}

impl Hub {
    fn new(run: &Run, dir: Scratch) -> Self {
        let policies = run.artwork.policies().unwrap();
        let data_dir = dir.path().to_owned();
        let providers = Providers::new(run, policy(""), &policies, Default::default(), data_dir);
        let (core, scratch) = core_with(CoreServices {
            providers,
            ..CoreServices::default()
        });
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();
        Self {
            core,
            session,
            dir,
            commands: std::cell::Cell::new(0),
            _scratch: scratch,
        }
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, (String, Value)> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
            panic!("a request gets a response");
        };
        let failed = |error: ritornel_contract::RpcError| {
            let why = error.data.details.get("reason").cloned();
            (error.message, why.unwrap_or_default())
        };
        response.outcome.map_err(failed)
    }

    fn set_as(&self, command: u8, mut params: Value) -> Result<Value, (String, Value)> {
        params["commandId"] = json!(CommandId::from(Id::from_bytes([command; 16])));
        self.call("providers.set", params)
    }

    fn set(&self, params: Value) -> Result<Value, (String, Value)> {
        self.commands.set(self.commands.get() + 1);
        self.set_as(self.commands.get(), params)
    }

    fn set_one(&self, params: Value) -> Result<Value, (String, Value)> {
        self.set(json!({ "providers": [params] }))
    }

    fn provider(&self, key: &str) -> Value {
        let list = self.call("providers.list", json!({})).unwrap();
        let mut providers = list["providers"].as_array().unwrap().iter();
        providers.find(|of| of["key"] == key).unwrap().clone()
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join(name)).ok()
    }
}

#[tokio::test]
async fn switch_and_option_hold_at_once_and_are_kept() {
    let fake = FakeMusicBrainz::start();
    let hub = Hub::new(&run(&fake), Scratch::new());
    assert!(hub.core.providers().catalogue.is_some());
    hub.session.subscribe(&[Topic::Servers]);
    let set = hub.set(json!({"providers": [
        {"key": "musicbrainz", "on": false},
        {"key": "itunes", "options": {"searchByNames": false}},
    ]}));
    let set = set.unwrap();
    assert_eq!(set["status"], "done");
    let by_call = json!({"value": false, "setBy": "call"});
    assert_eq!(set["list"]["providers"][0]["on"], by_call);
    assert_eq!(hub.provider("itunes")["options"]["searchByNames"], by_call);
    assert_eq!(
        hub.provider("itunes")["on"],
        json!({"value": true, "setBy": "default"})
    );
    assert!(hub.core.providers().catalogue.is_none());
    // It no longer looks anything up for a listener, which clients are told.
    let told = hub.session.drain();
    let is_status = |frame: &Frame| matches!(frame, Frame::Notification(_));
    assert_eq!(told.iter().filter(|frame| is_status(frame)).count(), 1);
    let stored = hub
        .core
        .with_stores(|stores| stores.server().provider_settings().unwrap())
        .unwrap();
    assert_eq!(stored.providers["musicbrainz"].on, Some(false));
    assert_eq!(stored.providers["itunes"].search_by_names, Some(false));

    hub.set(json!({ "enabled": false })).unwrap();
    assert!(!hub.core.providers().is_on("discogs"));
    hub.set(json!({"enabled": true, "providers": [{"key": "musicbrainz", "on": true}]}))
        .unwrap();
    assert!(hub.core.providers().catalogue.is_some());
}

/// A provider that is switched off and on again has the allowance that it had.
#[tokio::test]
async fn client_is_kept_unless_its_credential_is_another() {
    let fake = FakeMusicBrainz::start();
    let discogs = FakeDiscogs::start();
    let mut run = run(&fake);
    run.discogs.base_url = Some(discogs.base_url());
    let hub = Hub::new(&run, Scratch::new());
    let gate = || {
        let providers = hub.core.providers();
        let gates = providers.gates();
        gates
            .get("discogs")
            .map(|gate| std::ptr::from_ref(*gate).addr())
    };
    assert_eq!(gate(), None);
    hub.set_one(json!({"key": "discogs", "credential": "FIRST"}))
        .unwrap();
    let first = gate().unwrap();
    for on in [false, true] {
        hub.set_one(json!({"key": "discogs", "on": on})).unwrap();
        assert_eq!(gate().is_some(), on);
    }
    assert_eq!(gate(), Some(first));
    // One whose token was refused is asked again with another.
    super::lock(&hub.core.reconciler().availability)
        .denied
        .insert("discogs");
    assert_eq!(hub.provider("discogs")["credential"]["state"], "refused");
    hub.set_one(json!({"key": "discogs", "credential": "SECOND"}))
        .unwrap();
    assert_eq!(hub.provider("discogs")["credential"]["state"], "set");
    let providers = hub.core.providers();
    assert!(providers.gates().values().all(|gate| gate.is_bound()));
}

/// What cannot be kept changes nothing: the token of before is still asked with.
#[tokio::test]
async fn credential_that_cannot_be_kept_leaves_the_one_before() {
    let fake = FakeMusicBrainz::start();
    let hub = Hub::new(&run(&fake), Scratch::new());
    hub.set_one(json!({"key": "discogs", "credential": "FIRST"}))
        .unwrap();
    let discogs = || {
        let providers = hub.core.providers();
        let sources = &providers.credits.as_ref().unwrap().sources;
        let discogs = sources.iter().find(|of| of.description().key == "discogs");
        Arc::as_ptr(discogs.unwrap()).addr()
    };
    let before = discogs();
    // Nothing can take the place of a folder that holds something.
    let file = hub.dir.path().join("discogs.token");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    std::fs::write(file.join("in"), "").unwrap();
    let second =
        json!({"globalPause": true, "providers": [{"key": "discogs", "credential": "SECOND"}]});
    let (why, _) = hub.set_as(9, second.clone()).unwrap_err();
    assert!(why.contains("could not be kept"), "{why}");
    assert_eq!(discogs(), before);
    assert_eq!(
        hub.call("providers.list", json!({})).unwrap()["globalPause"],
        false
    );
    // The same call does all of it once it can.
    std::fs::remove_dir_all(&file).unwrap();
    hub.set_as(9, second).unwrap();
    assert_ne!(discogs(), before);
    assert_eq!(hub.file("discogs.token").as_deref(), Some("SECOND\n"));
    assert_eq!(
        hub.call("providers.list", json!({})).unwrap()["globalPause"],
        true
    );
}

#[tokio::test]
async fn credential_is_kept_in_its_own_file_alone() {
    let fake = FakeMusicBrainz::start();
    let mut run = run(&fake);
    let dir = Scratch::new();
    found(&mut run, &[], dir.path());
    let hub = Hub::new(&run, dir);
    for (key, before) in [
        ("discogs", "none"),
        ("fanarttv", "none"),
        ("theaudiodb", "set"),
    ] {
        let file = format!("{key}.token");
        let credential = || hub.provider(key)["credential"].clone();
        assert_eq!(
            credential(),
            json!({"state": before, "setBy": "default"}),
            "{key}"
        );
        let set = hub.set_one(json!({"key": key, "credential": " SENTINEL "}));
        assert!(!set.unwrap().to_string().contains("SENTINEL"));
        assert_eq!(hub.file(&file).as_deref(), Some("SENTINEL\n"), "{key}");
        crate::platform::assert_private_mode(&hub.dir.path().join(&file));
        assert_eq!(
            credential(),
            json!({"state": "set", "setBy": "call"}),
            "{key}"
        );
        hub.set_one(json!({"key": key, "credential": null}))
            .unwrap();
        assert_eq!(hub.file(&file), None, "{key}");
        assert_eq!(
            credential(),
            json!({"state": before, "setBy": "default"}),
            "{key}"
        );
    }
    assert_eq!(std::fs::read_dir(hub.dir.path()).unwrap().count(), 0);
    // Nothing in the database has it.
    hub.set_one(json!({"key": "discogs", "credential": "SENTINEL"}))
        .unwrap();
    let kept = hub.core.with_stores(|stores| {
        let read = |db: &rusqlite::Connection| {
            let mut kept = db.prepare(
                "SELECT value_json FROM server_setting UNION ALL
                 SELECT result_json FROM command_receipt",
            )?;
            let kept = kept.query_map([], |row| row.get::<_, String>(0))?;
            Ok(kept.collect::<Result<Vec<_>, _>>()?)
        };
        stores.server().read(read).unwrap()
    });
    let kept = kept.unwrap();
    assert!(!kept.is_empty());
    assert!(kept.iter().all(|row| !row.contains("SENTINEL")), "{kept:?}");
}

/// As after a reply that was lost, while another client has set something since.
#[tokio::test]
async fn command_sent_again_undoes_nothing() {
    let fake = FakeMusicBrainz::start();
    let hub = Hub::new(&run(&fake), Scratch::new());
    let first = json!({"globalPause": true, "providers":
        [{"key": "discogs", "credential": "FIRST", "pause": true}]});
    hub.set_as(1, first.clone()).unwrap();
    let list = hub.call("providers.list", json!({})).unwrap();
    assert_eq!(list["globalPause"], true);
    assert_eq!(hub.provider("discogs")["pause"], true);
    assert_eq!(hub.provider("itunes")["pause"], false);
    let second = json!({"globalPause": false, "providers":
        [{"key": "discogs", "credential": "SECOND", "pause": false}]});
    hub.set_as(2, second).unwrap();
    let again = hub.set_as(1, first).unwrap();
    assert_eq!(again["list"]["globalPause"], false);
    assert_eq!(hub.provider("discogs")["pause"], false);
    assert_eq!(hub.file("discogs.token").as_deref(), Some("SECOND\n"));
    // Another request with its ID is none of its.
    assert!(hub.set_as(1, json!({"globalPause": true})).is_err());
}

#[tokio::test]
async fn what_is_set_elsewhere_is_refused_and_changes_nothing() {
    let fake = FakeMusicBrainz::start();
    let mut run = run(&fake);
    run.origins = Origins {
        lookups_enabled: Some(Origin::Flag),
        lookups_itunes: Some(Origin::File),
        lookups_itunes_names: Some(Origin::File),
        ..Origins::default()
    };
    let dir = Scratch::new();
    let key_file = dir.path().join("fanarttv.key");
    crate::credential::write_secret(&key_file, "OWN").unwrap();
    found(&mut run, &[("RITORNEL_DISCOGS_TOKEN", "ENV")], dir.path());
    let hub = Hub::new(&run, dir);
    let set_by = |key: &str| hub.provider(key)["credential"]["setBy"].clone();
    assert_eq!(
        (set_by("discogs"), set_by("fanarttv")),
        (json!("environment"), json!("file"))
    );
    let before = hub.call("providers.list", json!({})).unwrap();
    for refused in [
        json!({"enabled": false}),
        json!({"providers": [{"key": "itunes", "on": false}]}),
        json!({"providers": [{"key": "itunes", "options": {"searchByNames": false}}]}),
        json!({"providers": [{"key": "discogs", "credential": "CALL"}]}),
        json!({"providers": [{"key": "discogs", "credential": null}]}),
        json!({"providers": [{"key": "fanarttv", "credential": "CALL"}]}),
        // Nor is what comes with it carried out.
        json!({"globalPause": true, "providers":
            [{"key": "theaudiodb", "credential": "CALL"}, {"key": "itunes", "on": false}]}),
    ] {
        let (_, reason) = hub.set(refused.clone()).unwrap_err();
        assert_eq!(reason, "set_elsewhere", "{refused}");
    }
    assert_eq!(hub.call("providers.list", json!({})).unwrap(), before);
    assert_eq!(hub.file("theaudiodb.token"), None);
    // A pause is an operator's, whatever sets the rest.
    hub.set_one(json!({"key": "itunes", "pause": true}))
        .unwrap();
}

#[tokio::test]
async fn change_that_means_nothing_is_refused() {
    let fake = FakeMusicBrainz::start();
    let hub = Hub::new(&run(&fake), Scratch::new());
    for (params, why) in [
        (json!({}), "name something to change"),
        (json!({"providers": [{"key": "itunes"}]}), "of iTunes"),
        (
            json!({"providers": [{"key": "tin", "on": true}]}),
            "no such provider",
        ),
        (
            json!({"providers": [{"key": "itunes", "on": true}, {"key": "itunes", "pause": true}]}),
            "named twice",
        ),
        (
            json!({"providers": [{"key": "itunes", "credential": "A"}]}),
            "takes no credential",
        ),
        (
            json!({"providers": [{"key": "discogs", "options": {"searchByNames": true}}]}),
            "no such option",
        ),
        (
            json!({"providers": [{"key": "discogs", "credential": " "}]}),
            "cannot be",
        ),
        (
            json!({"providers": [{"key": "discogs", "credential": "A\nB"}]}),
            "cannot be",
        ),
        (
            json!({"providers": [{"key": "theaudiodb", "credential": "../A"}]}),
            "cannot be",
        ),
        (
            json!({"providers": [{"key": "lastfm", "on": true}]}),
            "lastfm.setScrobbling",
        ),
    ] {
        let (said, _) = hub.set(params.clone()).unwrap_err();
        assert!(said.contains(why), "{params}: {said}");
        assert!(!said.contains("../A"), "{said}");
    }
    assert_eq!(std::fs::read_dir(hub.dir.path()).unwrap().count(), 0);
}

const DISC: &str = "49HHV7Eb8UKF3aQiNmu1GR8vKTY-";

/// The address of a MusicBrainz that gives these replies, one to a connection, and lets go
/// of its port as it gives the last.
fn leaving(replies: &[(&'static str, &str)]) -> String {
    use std::io::{BufRead as _, BufReader, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let replies: Vec<_> = replies
        .iter()
        .map(|(head, body)| (*head, (*body).to_owned()))
        .collect();
    std::thread::spawn(move || {
        let mut listener = Some(listener);
        for (at, (head, body)) in replies.iter().enumerate() {
            let (mut stream, _) = listener.as_ref().unwrap().accept().unwrap();
            let asked = BufReader::new(&stream).lines();
            asked.map(Result::unwrap).find(|line| line.is_empty());
            // The port is its own until the next connection is to be refused.
            if at + 1 == replies.len() {
                listener.take();
            }
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 {head}\r\nContent-Type: application/json\r\n\
                 Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    url
}

/// The services of a hub that asks the MusicBrainz at this address, without a pause.
fn asking(url: &str) -> CoreServices {
    let run = Run::default();
    let musicbrainz = ritornel_musicbrainz::MusicBrainz::on_loopback(url).unwrap();
    let source = crate::providers::services_over(musicbrainz, policy(""));
    let policies = run.artwork.policies().unwrap();
    CoreServices {
        providers: Providers::of(&run, true, Some(source), &policies),
        ..CoreServices::default()
    }
}

/// Asks about a disc through the hub's gate, and says why there was no answer.
async fn fails(core: &Core) -> ritornel_source::Error {
    let catalogue = core.providers().catalogue.clone().unwrap();
    let question = catalogue.disc(DISC);
    let asked = catalogue.ask(&question, ritornel_source::Priority::Background);
    asked.await.unwrap_err()
}

/// How many minutes MusicBrainz is still left alone, counting one begun as whole.
fn rest(core: &Core) -> Option<u64> {
    let availability = super::lock(&core.reconciler().availability);
    let until = availability.rests.get("musicbrainz")?;
    let left = until.saturating_duration_since(tokio::time::Instant::now());
    Some(left.as_secs().div_ceil(60))
}

const REFUSED: (&str, &str) = ("400 Bad Request", "{}");
const FAILED: (&str, &str) = ("500 Internal Server Error", "{}");

/// The fifth is tried twice, and finds nobody the second time.
#[tokio::test]
async fn service_in_trouble_has_its_hour_though_it_goes_away() {
    let url = leaving(&[REFUSED, REFUSED, REFUSED, REFUSED, FAILED]);
    let (core, scratch) = core_with(asking(&url));
    crate::testing::create_library(&core);
    for _ in 0..5 {
        assert_eq!(rest(&core), None);
        assert!(!fails(&core).await.is_unreached());
    }
    assert_eq!(rest(&core), Some(60));
    assert!(fails(&core).await.is_held());
    // Another start goes on with it.
    let (again, _) = crate::identifying::tests::reopened(&core, &scratch, asking(&url));
    assert_eq!(rest(&again), Some(60));
}

/// It had the request that led to the next.
#[tokio::test]
async fn request_before_the_failed_connection_reached_the_service() {
    const MOVED: (&str, &str) = ("302 Found\r\nLocation: /elsewhere", "");
    // As many releases as a page holds, so there may be more.
    let releases: Vec<Value> = (0..25).map(|n| json!({"id": n.to_string()})).collect();
    let page = json!({"id": DISC, "releases": releases}).to_string();
    for before in [FAILED, MOVED, ("200 OK", &page)] {
        let (core, _scratch) = core_with(asking(&leaving(&[before])));
        let failed = fails(&core).await;
        assert!(
            failed.to_string().ends_with("could not be reached"),
            "{failed}"
        );
        assert!(!failed.is_unreached(), "{}", before.0);
    }
}

/// Two have reached it, so the connections that fail make the five with them.
#[tokio::test]
async fn hour_that_a_failed_connection_begins_is_kept() {
    let url = leaving(&[REFUSED, REFUSED]);
    let (core, scratch) = core_with(asking(&url));
    crate::testing::create_library(&core);
    for is_unreached in [false, false, true, true, true] {
        assert_eq!(rest(&core), None);
        assert_eq!(fails(&core).await.is_unreached(), is_unreached);
    }
    assert_eq!(rest(&core), Some(60));
    let (again, _) = crate::identifying::tests::reopened(&core, &scratch, asking(&url));
    assert_eq!(rest(&again), Some(60));
}

/// Another start may be on another network.
#[tokio::test]
async fn start_forgets_a_rest_for_want_of_a_network() {
    // No test is ever given this port, so it stays without a listener.
    let nobody = "http://127.0.0.1:1/";
    let (core, scratch) = core_with(asking(nobody));
    crate::testing::create_library(&core);
    for _ in 0..5 {
        assert_eq!(rest(&core), None);
        assert!(fails(&core).await.is_unreached());
    }
    assert_eq!(rest(&core), Some(1));
    assert!(fails(&core).await.is_held());
    let (again, _) = crate::identifying::tests::reopened(&core, &scratch, asking(nobody));
    assert_eq!(rest(&again), None);
}
