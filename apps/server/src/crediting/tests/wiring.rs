//! What switches the requests off, by a server that is set up as `serve` sets
//! one up: from its `config.toml`, its flags and its environment.

use ritornel_client::Client;
use ritornel_contract::methods::{LibraryCoverageSubjects, LibraryCreate, LibraryScan, SourcesAdd};

use super::*;
use crate::identifying::tests::at;

/// A server on `data`, by the settings there and in this environment.
async fn served(data: &Path, no_lookups: bool, env: &[(&str, &str)]) -> crate::Server {
    let held = crate::HeldDir::take(data.to_owned()).unwrap();
    let env = crate::testing::env(env);
    let flags = crate::config::Flags {
        no_lookups,
        no_volumes: true,
        no_media_session: true,
        no_watch: true,
        ..Default::default()
    };
    let settings = crate::config::load(data, &flags, &env).unwrap();
    crate::Server::start_run(
        held,
        crate::Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(ritornel_engine::OsEntropy),
        crate::Bounds::default(),
        crate::Run {
            keep_awake: false,
            discogs: crate::serve::discogs(&env, data),
            ..crate::serve::configured(&settings)
        },
    )
    .await
    .unwrap()
}

async fn connected(server: &crate::Server) -> Client {
    let (outgoing, incoming) = server.connect_in_memory(ritornel_contract::TokenRole::Owner);
    let client = Client::over_memory(outgoing, incoming);
    let hello = json!({"name": "test", "kind": "cli", "version": "1",
        "contractVersion": ritornel_contract::CONTRACT_VERSION,
        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION});
    let hello = serde_json::from_value(hello).unwrap();
    client.hello(&hello).await.unwrap();
    client
}

/// Makes a library of the music in this folder.
async fn scanned(server: &crate::Server, music: &Path) {
    let client = connected(server).await;
    fn params<T: serde::de::DeserializeOwned>(key: u8, mut params: Value) -> T {
        params["commandId"] = json!(CommandId::from(Id::from_bytes([key; 16])));
        serde_json::from_value(params).unwrap()
    }
    let create = params(1, json!({}));
    client.call::<LibraryCreate>(&create).await.unwrap();
    let add = params(2, json!({"name": "music", "path": music.to_str().unwrap()}));
    let added = client.call::<SourcesAdd>(&add).await.unwrap();
    let scan = params(3, json!({"sourceId": added.source.source_id}));
    client.call::<LibraryScan>(&scan).await.unwrap();
}

/// Waits until a server has nothing left to look up.
async fn settled(server: &crate::Server) {
    idle(server.core()).await;
}

/// The release is looked up for credits. Its artist has no pictures to ask for.
fn describe(musicbrainz: &FakeMusicBrainz, first: u64) {
    let mut release = described(1, &[format!("release/{first}")]);
    release["artist-credit"][0]["artist"]["id"] = json!("125ec42a-7229-4250-afc5-e057484327fe");
    musicbrainz.release(&release_id(1), &release);
}

/// Stops a server while it waits for Discogs, and runs another on the same
/// data, with `file` in its `config.toml`. Both have a token. Gives how often MusicBrainz
/// and Discogs were asked by the other until nothing was left.
async fn asked_by_the_next(file: &str, no_lookups: bool) -> (usize, usize) {
    let scratch = Scratch::new();
    let [data, music] = ["data", "music"].map(|name| scratch.path().join(name));
    std::fs::create_dir(&data).unwrap();
    write_tagged(&music, "Album 1", &release_id(1));
    let (musicbrainz, discogs) = (FakeMusicBrainz::start(), FakeDiscogs::start());
    let first = edition(1, 1);
    describe(&musicbrainz, first);
    let held = discogs.hold(first);
    let config = |more: &str| {
        let config = format!("{more}{}", at(&musicbrainz));
        std::fs::write(data.join("config.toml"), config).unwrap();
    };
    let url = discogs.base_url();
    let env = [
        ("RITORNEL_DISCOGS_TOKEN", "SENTINEL"),
        ("RITORNEL_TEST_DISCOGS_URL", url.as_str()),
    ];
    config("");
    let server = served(&data, false, &env).await;
    scanned(&server, &music).await;
    until("asked Discogs", || !discogs.seen().is_empty()).await;
    server.stop().await.unwrap();
    drop(held);
    // The next run has everything to ask.
    let library = rusqlite::Connection::open(data.join("library.db")).unwrap();
    library.execute("DELETE FROM credit_document", []).unwrap();
    drop(library);
    for nth in 1..=2 {
        discogs.release(edition(1, nth), &printed(1, edition(1, nth), 3));
    }
    let listed = [(first, 1987), (edition(1, 2), 1988)];
    discogs.versions(master(1), 1, &versions(&listed));
    let before = (musicbrainz.seen().len(), discogs.seen().len());

    config(file);
    let server = served(&data, no_lookups, &env).await;
    let asked = || {
        let (musicbrainz, discogs) = (musicbrainz.seen().len(), discogs.seen().len());
        (musicbrainz - before.0, discogs - before.1)
    };
    settled(&server).await;
    server.stop().await.unwrap();
    asked()
}

#[tokio::test]
async fn neither_service_is_asked_once_lookups_are_off() {
    let off = "[lookups]\nenabled = false\n";
    for (file, no_lookups) in [(off, false), ("", true)] {
        assert_eq!(asked_by_the_next(file, no_lookups).await, (0, 0), "{file}");
    }
}

/// The same server asks both with lookups on.
#[tokio::test]
async fn both_services_are_asked_with_lookups_on() {
    assert_eq!(asked_by_the_next("", false).await, (1, 3));
}

/// A switch of its own turns each off. Without what MusicBrainz says, Discogs has
/// nothing to be asked by.
#[tokio::test]
async fn each_service_has_a_switch() {
    for (off, asked) in [("discogs", (1, 0)), ("musicbrainz", (0, 0))] {
        let file = format!("[lookups]\n{off} = false\n");
        assert_eq!(asked_by_the_next(&file, false).await, asked, "{off}");
    }
}

/// Runs a server on `data` until nothing is left to look up, with no token but the one
/// in the file there.
async fn run_with_file(
    data: &Path,
    discogs: &FakeDiscogs,
    before_it_ends: impl AsyncFn(&crate::Server),
) {
    let url = discogs.base_url();
    let server = served(data, false, &[("RITORNEL_TEST_DISCOGS_URL", &url)]).await;
    before_it_ends(&server).await;
    until("asked Discogs", || !discogs.seen().is_empty()).await;
    settled(&server).await;
    server.stop().await.unwrap();
}

/// The token of the file in the data directory counts as the one of the
/// environment does. One that was refused is not used again, and another one is
/// once the server starts with it.
#[tokio::test]
async fn token_is_read_from_its_file_at_each_start() {
    let scratch = Scratch::new();
    let [data, music] = ["data", "music"].map(|name| scratch.path().join(name));
    std::fs::create_dir(&data).unwrap();
    write_tagged(&music, "Album 1", &release_id(1));
    let (musicbrainz, discogs) = (FakeMusicBrainz::start(), FakeDiscogs::start());
    let first = edition(1, 1);
    describe(&musicbrainz, first);
    std::fs::write(data.join("config.toml"), at(&musicbrainz)).unwrap();
    // As its owner alone may read it.
    let write_token = |token: &str| {
        let mut file = tempfile::NamedTempFile::new_in(&data).unwrap();
        std::io::Write::write_all(&mut file, token.as_bytes()).unwrap();
        file.persist(data.join(ritornel_discogs::TOKEN_FILE))
            .unwrap();
    };
    write_token("OLD\n");
    discogs.refuse(first, 401, &[]);
    run_with_file(&data, &discogs, async |server| {
        scanned(server, &music).await
    })
    .await;
    let sent = || -> Vec<String> {
        let seen = discogs.seen().into_iter();
        seen.map(|seen| seen.authorization).collect()
    };
    assert_eq!(sent(), ["Discogs token=OLD"]);

    write_token("NEW\n");
    discogs.release(first, &printed(1, first, 3));
    discogs.versions(master(1), 1, &versions(&[(first, 1987)]));
    run_with_file(&data, &discogs, async |_| {
        until("asked for the list", || discogs.seen().len() == 3).await;
    })
    .await;
    assert_eq!(sent()[1..], ["Discogs token=NEW", "Discogs token=NEW"]);
}

fn registry(run: crate::Run) -> Providers {
    let dir = Scratch::new();
    let policies = run.artwork.policies().unwrap();
    let data_dir = dir.path().to_owned();
    Providers::new(&run, policy(""), &policies, Default::default(), data_dir)
        .with_lastfm(run.lastfm, dir.path())
}

#[test]
fn switch_of_all_leaves_lastfm_alone() {
    let fake = FakeMusicBrainz::start();
    let mut run = crate::Run {
        musicbrainz: crate::MusicBrainzServer::new(Some(&fake.base_url()), Some(0)).unwrap(),
        ..Default::default()
    };
    let providers = registry(run.clone());
    assert!(!providers.enabled.value);
    assert!(providers.catalogue.is_none());
    assert!(providers.online.is_none());
    assert!(providers.credits.is_none());
    assert!(providers.artwork.is_none());
    assert!(providers.lastfm.is_some());
    assert!(!providers.has("lastfm"));

    run.lookups.enabled = true;
    assert!(registry(run.clone()).catalogue.is_some());
    run.lookups.musicbrainz = false;
    assert!(registry(run).catalogue.is_none());
}

#[tokio::test]
async fn stopping_discogs_pictures_stops_the_same_client_for_credits() {
    let musicbrainz = FakeMusicBrainz::start();
    let discogs = FakeDiscogs::start();
    let run = crate::Run {
        musicbrainz: crate::MusicBrainzServer::new(Some(&musicbrainz.base_url()), Some(0)).unwrap(),
        lookups: Lookups {
            enabled: true,
            musicbrainz: false,
            ..Default::default()
        },
        discogs: DiscogsRun {
            token: Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).ok(),
            base_url: Some(discogs.base_url()),
            ..Default::default()
        },
        ..Default::default()
    };
    let providers = registry(run);
    assert!(providers.online.is_none());
    assert!(providers.catalogue.is_none());
    providers.artwork.unwrap().stop();
    let credits = providers.credits.unwrap();
    let source = credits.by_key("discogs").unwrap();
    let id = ExternalId::new("discogs:release", "123");
    let error = source
        .release_credits(&id, Priority::Background)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Discogs lookup stopped");
    assert!(discogs.seen().is_empty());
}

fn at_mirror(fake: &FakeMusicBrainz) -> CoreServices {
    let run = crate::Run {
        musicbrainz: crate::MusicBrainzServer::new(Some(&fake.base_url()), Some(0)).unwrap(),
        lookups: Lookups {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    CoreServices {
        providers: registry(run),
        ..Default::default()
    }
}

async fn manual(core: &Core) -> Result<ritornel_source::Reply, SourceError> {
    let catalog = core.providers().catalogue.clone().unwrap();
    let question = catalog.disc(crate::dispatch::corrections::tests::DISC);
    catalog.ask(&question, Priority::Interactive).await
}

async fn failed_lookup(data: &Path, mirror: &FakeMusicBrainz) {
    let music = data.join("music");
    write_tagged(&music, "Album 1", &release_id(1));
    mirror.reply(&release_id(1), 400, "bad");
    std::fs::write(data.join("config.toml"), at(mirror)).unwrap();
    let server = served(data, false, &[]).await;
    scanned(&server, &music).await;
    until("asked the mirror", || !mirror.seen().is_empty()).await;
    settled(&server).await;
    server
        .core()
        .with_stores(|stores| {
            let store = stores.server();
            let failures = store.provider_failures(0).unwrap();
            assert_eq!(failures.len(), 1);
            let subject = &failures[0].0.subject;
            let subjects = [subject.clone()].into();
            let last = store.last_failures(&subjects, &["identify"], Some("musicbrainz"));
            assert_eq!(last.unwrap()[subject].0, "musicbrainz");
        })
        .unwrap();
    server.stop().await.unwrap();

    let db = std::fs::read(data.join("server.db")).unwrap();
    let url = url::Url::parse(&mirror.base_url()).unwrap();
    let origin = url.origin().ascii_serialization();
    assert!(
        !db.windows(origin.len())
            .any(|bytes| bytes == origin.as_bytes())
    );
}

async fn identification(server: &crate::Server, state: &str) -> ritornel_contract::CoverageSubject {
    let params = json!({"measure": "identification", "state": state});
    let params = serde_json::from_value(params).unwrap();
    let client = connected(server).await;
    let page = client
        .call::<LibraryCoverageSubjects>(&params)
        .await
        .unwrap();
    let [subject] = page.subjects.try_into().unwrap();
    subject
}

async fn retry_succeeds(data: &Path, mirror: &FakeMusicBrainz) {
    let before = mirror.seen().len();
    mirror.release(&release_id(1), &described(1, &[]));
    std::fs::write(data.join("config.toml"), at(mirror)).unwrap();
    let server = served(data, false, &[]).await;
    settled(&server).await;
    assert!(mirror.seen().len() > before);
    assert_eq!(identification(&server, "fetched").await.failure, None);
    let failures = server
        .core()
        .with_stores(|stores| stores.server().provider_failures(0));
    assert_eq!(failures.unwrap().unwrap(), []);
    server.stop().await.unwrap();
}

#[tokio::test]
async fn failed_lookup_waits_only_at_the_same_origin() {
    let scratch = tempfile::tempdir().unwrap();
    let data = scratch.path();
    let first = FakeMusicBrainz::start();
    failed_lookup(data, &first).await;
    for config in [at(&first), at(&first).replace("/ws/2/", "/alt/ws/2/")] {
        std::fs::write(data.join("config.toml"), config).unwrap();
        let server = served(data, false, &[]).await;
        settled(&server).await;
        assert_eq!(first.seen().len(), 1);
        let failure = identification(&server, "failed").await.failure.unwrap();
        assert_eq!(failure.provider, "musicbrainz");
        server.stop().await.unwrap();
    }
    retry_succeeds(data, &FakeMusicBrainz::start()).await;
}

#[tokio::test]
async fn legacy_failure_clears_on_restart() {
    let scratch = tempfile::tempdir().unwrap();
    let data = scratch.path();
    let mirror = FakeMusicBrainz::start();
    failed_lookup(data, &mirror).await;
    // Before origin scoping only the 20-byte input version was stored.
    let db = rusqlite::Connection::open(data.join("server.db")).unwrap();
    let legacy = "UPDATE provider_attempt SET input_version = substr(input_version, 1, 20)
                  WHERE provider = 'musicbrainz'";
    assert_eq!(db.execute(legacy, []).unwrap(), 1);
    drop(db);
    retry_succeeds(data, &mirror).await;
}

#[tokio::test]
async fn manual_wait_survives_restart_but_does_not_follow_a_mirror() {
    use crate::dispatch::corrections::tests::DISC;
    let first = FakeMusicBrainz::start();
    let other = FakeMusicBrainz::start();
    first.refuse_once(DISC, 0, 429, &[("Retry-After", "3600")]);
    let rig = Rig::new(1, With::Token);
    let reopen = |fake| reopened(&rig.core, &rig.scratch, at_mirror(fake)).0;
    for _ in 0..2 {
        let core = reopen(&first);
        let error = manual(&core).await.unwrap_err();
        assert!(error.retry_after().unwrap() > Duration::from_secs(3500));
    }
    assert_eq!(first.seen().len(), 1);
    let _ = manual(&reopen(&other)).await;
    assert_eq!(other.seen().len(), 1);
}

#[tokio::test]
async fn implausible_date_saves_at_most_one_day() {
    use crate::dispatch::corrections::tests::DISC;
    let fake = FakeMusicBrainz::start();
    let headers = [("Retry-After", "Fri, 01 Jan 9999 00:00:00 GMT")];
    fake.refuse_once(DISC, 0, 429, &headers);
    let rig = Rig::new(1, With::Token);
    for _ in 0..2 {
        let core = reopened(&rig.core, &rig.scratch, at_mirror(&fake)).0;
        let wait = manual(&core).await.unwrap_err().retry_after().unwrap();
        assert!(wait > Duration::from_secs(86_300));
        assert!(wait <= Duration::from_secs(86_400));
    }
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn credit_failures_hold_manual_corrections_across_restart() {
    let fake = FakeMusicBrainz::start();
    let rig = Rig::new(1, With::Token);
    let reopen = || reopened(&rig.core, &rig.scratch, at_mirror(&fake)).0;
    let core = reopen();
    let credits = core.providers().credits.clone().unwrap();
    let source = credits.by_key("musicbrainz").unwrap();
    for n in 1..=5 {
        fake.refuse(&release_id(n), 400);
        let id = ExternalId::new("musicbrainz:release", release_id(n));
        assert!(
            source
                .release_credits(&id, Priority::Background)
                .await
                .is_err()
        );
    }
    assert!(manual(&core).await.unwrap_err().is_held());
    let held = manual(&reopen()).await.unwrap_err();
    assert!(held.is_held() && held.is_busy());
    assert!(held.retry_after().unwrap() > Duration::from_secs(3500));
    assert_eq!(fake.seen().len(), 5);
}

#[tokio::test]
async fn pause_covers_a_service_connected_later() {
    let fake = FakeMusicBrainz::start();
    let rig = Rig::new(1, With::NoLookups);
    let pause = |on| crate::testing::pause(&rig.core, None, on);
    pause(true);
    let (core, _) = reopened(&rig.core, &rig.scratch, at_mirror(&fake));
    assert!(manual(&core).await.unwrap_err().is_held());
    assert!(fake.seen().is_empty());
    pause(false);
    let _ = manual(&core).await;
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn a_pause_during_the_first_request_blocks_a_redirect() {
    use crate::dispatch::corrections::tests::DISC;
    let fake = FakeMusicBrainz::start();
    let (core, _scratch) = crate::testing::core_with(at_mirror(&fake));
    let held = fake.hold(DISC);
    fake.reply_page_with(DISC, 0, 302, &[("Location", "/ws/2/redirected")], "");
    let active = Arc::clone(&core);
    let task = tokio::spawn(async move { manual(&active).await });
    until("first send", || !fake.seen().is_empty()).await;
    crate::testing::pause(&core, Some("musicbrainz"), true);
    drop(held);
    assert!(task.await.unwrap().unwrap_err().is_held());
    assert_eq!(fake.seen().len(), 1);
}
