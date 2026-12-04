//! Verify transcode commands against a running library hub.

use super::support::{Scratch, Server, json, ok, ritornelctl};
use std::path::Path;

#[test]
fn transcode_inspects_the_hub_says_what_came_of_each_track_and_prunes() {
    use ritornel_client::contract::methods::ListOpen;
    use ritornel_client::contract::{
        CONTRACT_VERSION, ClientKind, HelloParams, ListKind, ListOpenParams, MIN_CONTRACT_VERSION,
        Row,
    };

    let scratch = Scratch::new("ritornelctl-transcode-");
    let dir = scratch.data_dir();
    let music = scratch.0.join("masters");
    std::fs::create_dir_all(&music).unwrap();
    // Three songs: one lossless, one lossy that is sent as it is, and one
    // lossy in a container no tag is written to.
    for name in ["b.no-artist.flac", "a.retagged.mp3", "a.ogg"] {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/audio")
                .join(name),
            music.join(name),
        )
        .unwrap();
    }
    let server = Server::start(
        &dir,
        &[
            ("RITORNEL_TRANSCODE_WORKERS", "2"),
            ("RITORNEL_TRANSCODE_CACHE_SIZE", "8 MiB"),
        ],
    );
    ok(&dir, &["library", "create"]);
    ok(&dir, &["scan", music.to_str().unwrap()]);
    let ids = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let c = ritornel_client::local::find(&dir)
                .await
                .unwrap()
                .connect()
                .await
                .unwrap();
            c.hello(&HelloParams {
                name: "test".into(),
                version: "1".into(),
                kind: ClientKind::Cli,
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
                presence: None,
            })
            .await
            .unwrap();
            let songs = c
                .call::<ListOpen>(&ListOpenParams {
                    kind: ListKind::Songs,
                    query: Default::default(),
                    window: Some(ritornel_client::contract::Window {
                        offset: 0,
                        limit: 10,
                    }),
                    replaces: None,
                })
                .await
                .unwrap();
            songs
                .rows
                .into_iter()
                .filter_map(|row| match row {
                    Row::Song(s) => {
                        let codec = s.copies.first().map(|copy| copy.format.codec.clone());
                        Some((codec.unwrap(), s.appearance_id.to_string()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
    assert_eq!(ids.len(), 3);
    let of = |codec: &str| -> &str {
        let (_, id) = ids.iter().find(|(found, _)| found == codec).unwrap();
        id
    };
    let (flac, mp3, ogg) = (of("flac"), of("mp3"), of("vorbis"));
    let stats = json(&dir, &["transcode", "stats"]);
    let encoders = json(&dir, &["transcode", "encoders"]);
    assert_eq!(encoders, stats["encoders"]);
    for encoder in encoders.as_array().unwrap() {
        assert!(encoder["version"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(!encoder["formats"].as_array().unwrap().is_empty());
    }
    assert_eq!(stats["budgetBytes"]["value"], 8 << 20);
    assert_eq!(stats["workers"]["setBy"], "environment");
    assert_eq!(
        stats["profiles"]["value"]["passthrough-flac"]["target"]["codec"],
        "flac"
    );
    assert_eq!(stats, json(&dir, &["settings"])["transcode"]);
    assert_eq!(stats["usedBytes"], 0);
    assert_eq!(
        stats["profiles"]["value"]["opus-160"]["target"]["bitrateKbps"],
        160
    );
    assert_eq!(
        stats["profiles"]["value"]["opus-160"]["dsp"]["replayGain"],
        "off"
    );
    // Nothing is encoded for what is sent as it is.
    let sent = json(
        &dir,
        &[
            "transcode",
            "run",
            "--profile",
            "passthrough-flac",
            mp3,
            flac,
        ],
    );
    assert_eq!(sent["job"]["state"], "succeeded");
    let items = sent["transcodes"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for (item, id) in items.iter().zip([mp3, flac]) {
        assert_eq!(item["appearanceId"], id);
        assert_eq!(item["outcome"], "passed_through");
    }
    // One that cannot be sent says nothing of the others, and the command
    // fails.
    let (code, out, error) = ritornelctl(
        &dir,
        &[
            "transcode",
            "run",
            "--profile",
            "passthrough-flac",
            "--json",
            ogg,
            flac,
        ],
    );
    assert_eq!(code, Some(1));
    assert!(error.contains("1 track was blocked or failed"), "{error}");
    let blocked: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(blocked["job"]["state"], "succeeded");
    assert_eq!(blocked["job"]["failed"], 1);
    assert_eq!(blocked["transcodes"][0]["outcome"], "blocked");
    assert_eq!(blocked["transcodes"][0]["reason"], "no_format");
    assert_eq!(blocked["transcodes"][1]["outcome"], "passed_through");
    assert_eq!(json(&dir, &["transcode", "stats"])["derivatives"], 0);
    let mut made = 0;
    for encoder in encoders.as_array().unwrap() {
        let profile = match encoder["family"].as_str().unwrap() {
            "lame" => "mp3-v2",
            "opusenc" => "opus-160",
            // Every master here is within what it would be brought down to.
            "flac" => continue,
            family => panic!("unknown encoder {family}"),
        };
        made += 1;
        let result = json(&dir, &["transcode", "run", "--profile", profile, flac, mp3]);
        let encoded = &result["transcodes"][0];
        assert_eq!(encoded["outcome"], "encoded");
        assert!(encoded["sizeBytes"].as_u64().unwrap() > 0);
        assert_eq!(encoded["key"].as_str().unwrap().len(), 64);
        assert_eq!(encoded["fileHash"], encoded["sampledHash"]);
        // Lossy audio is never encoded again.
        assert_eq!(result["transcodes"][1]["outcome"], "passed_through");
    }
    assert_eq!(json(&dir, &["transcode", "stats"])["derivatives"], made);
    let (code, _, stderr) = ritornelctl(&dir, &["transcode", "run", "--profile", "missing", flac]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("unknown transcode profile"), "{stderr}");
    assert_eq!(
        json(&dir, &["transcode", "prune"])["job"]["state"],
        "succeeded"
    );
    assert_eq!(json(&dir, &["transcode", "stats"])["usedBytes"], 0);
    server.stop();
}
