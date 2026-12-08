//! `ritornelctl devices` against a running hub: a folder is added, set up,
//! synced, changed and forgotten.

use std::path::Path;

use super::support::{Scratch, Server, json, ok, ritornelctl, until};

#[test]
fn a_folder_is_added_synced_and_forgotten_from_the_command_line() {
    let scratch = Scratch::new("ritornelctl-devices-");
    let dir = scratch.data_dir();
    let music = scratch.0.join("music");
    std::fs::create_dir_all(&music).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
    for name in ["a.mp3", "a.retagged.mp3", "rg.mp3"] {
        std::fs::copy(fixtures.join(name), music.join(name)).unwrap();
    }
    let _server = Server::start(&dir, &[]);
    // A server with no library syncs nothing.
    let (code, _, stderr) = ritornelctl(&dir, &["devices", "list"]);
    assert_eq!(code, Some(1), "{stderr}");
    ok(&dir, &["library", "create"]);
    assert_eq!(ok(&dir, &["devices", "list"]), "There are no devices.\n");
    ok(&dir, &["scan", music.to_str().unwrap()]);

    let folder = scratch.0.join("car");
    std::fs::create_dir(&folder).unwrap();
    let added = json(
        &dir,
        &[
            "devices",
            "add-folder",
            folder.to_str().unwrap(),
            "--purpose",
            "plain-copy",
        ],
    );
    assert_eq!(added["device"]["name"], "car");
    let id = added["device"]["deviceId"].as_str().unwrap();
    let idle =
        |found: &serde_json::Value| found["activity"] == "idle" && found["plan"]["basis"] == "live";
    until(&dir, &["devices", "get", "car"], idle);
    let rules = scratch.0.join("rules.json");
    std::fs::write(
        &rules,
        r#"[{"syncRuleId": "syncrule_0190d5a41c2b70008000000000000001", "role": "in_order",
             "list": "tracks", "query": {}, "unit": "tracks"}]"#,
    )
    .unwrap();
    ok(
        &dir,
        &[
            "devices",
            "set",
            "CAR",
            "--name",
            "The car",
            "--rules",
            rules.to_str().unwrap(),
            "--when-full",
            "fill",
        ],
    );
    let found = json(&dir, &["devices", "get", id]);
    assert_eq!(found["name"], "The car");
    assert_eq!(found["settings"]["whenFull"], "fill");
    let wanted = found["plan"]["counts"]["add"]["tracks"].as_u64().unwrap();
    assert!(wanted > 0);
    let text = ok(&dir, &["devices", "get", "the car"]);
    assert!(
        text.contains(&format!("{wanted} to add")) && text.contains("new"),
        "{text}"
    );
    let rows = json(&dir, &["devices", "actions", "The car", "--kind", "add"]);
    assert_eq!(rows["total"], wanted);
    let groups = ok(
        &dir,
        &["devices", "actions", "The car", "--group-by", "album"],
    );
    assert!(groups.contains("album:"), "{groups}");
    ok(&dir, &["devices", "formats", "The car"]);

    // The first sync says that the folder becomes Ritornel's.
    let (code, _, stderr) = ritornelctl(&dir, &["devices", "sync", "The car"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("beginAgain"), "{stderr}");
    let synced = ok(&dir, &["devices", "sync", "The car", "--begin-again"]);
    assert!(synced.contains("complete"), "{synced}");
    assert!(folder.join(".ritornel/root.json").exists());
    assert_eq!(
        json(&dir, &["devices", "get", "The car"])["facts"]["tracks"],
        wanted
    );
    let done = ok(&dir, &["devices", "actions", "The car", "--run"]);
    assert_eq!(done.matches("done").count() as u64, wanted, "{done}");
    assert!(ok(&dir, &["devices", "list"]).contains("The car"));

    // A changed file is a conflict, and a choice on it is made by its ID.
    let row = &json(&dir, &["devices", "actions", "The car", "--run"])["rows"][0];
    let title = row["title"].as_str().unwrap();
    let changed = find(&folder.join("Music"), title);
    std::fs::write(&changed, b"another file").unwrap();
    let (code, ..) = ritornelctl(&dir, &["devices", "sync", "The car"]);
    assert_eq!(code, Some(1), "what is there has changed");
    until(&dir, &["devices", "get", "The car"], |found| {
        idle(found) && found["plan"]["counts"]["conflict"]["tracks"] == 1
    });
    let conflict = &json(
        &dir,
        &["devices", "actions", "The car", "--kind", "conflict"],
    )["rows"][0];
    let conflict = conflict["syncActionId"].as_str().unwrap();
    let (code, ..) = ritornelctl(&dir, &["devices", "resolve", "The car", "keep-library"]);
    assert_eq!(code, Some(2), "neither a conflict nor all of them");
    ok(
        &dir,
        &["devices", "resolve", "The car", "keep-library", conflict],
    );
    ok(&dir, &["devices", "sync", "The car"]);
    assert_ne!(std::fs::read(&changed).unwrap(), b"another file");
    // One that is not waited for is answered as it was accepted.
    until(&dir, &["devices", "get", "The car"], idle);
    let started = json(&dir, &["devices", "sync", "The car", "--no-wait"]);
    assert_eq!(started["status"], "accepted");
    let job = started["job"]["jobId"].as_str().unwrap();
    assert!(started["syncRunId"].is_string() && started.get("deviceId").is_none());
    until(&dir, &["jobs", job], |found| {
        found["job"]["state"] == "succeeded"
    });

    assert!(ok(&dir, &["devices", "plays", "The car"]).contains("No plays"));
    ok(&dir, &["devices", "unmanaged", "The car"]);
    let (code, _, stderr) = ritornelctl(&dir, &["devices", "eject", "The car"]);
    assert_eq!(code, Some(1), "{stderr}");
    until(&dir, &["devices", "get", "The car"], idle);
    ok(&dir, &["devices", "forget", "The car"]);
    assert_eq!(ok(&dir, &["devices", "list"]), "There are no devices.\n");
    let (code, ..) = ritornelctl(&dir, &["devices", "get", "The car"]);
    assert_eq!(code, Some(1));
    for wrong in [
        &["devices"][..],
        &["devices", "add-folder", "x", "--purpose", "boat"],
        &["devices", "set", "car", "--format", "wma"],
        &["devices", "actions", "car", "--parent", "album:none"],
    ] {
        let (code, _, stderr) = ritornelctl(&dir, wrong);
        // A folder that is not there is looked for before its purpose is
        // read.
        assert!(
            code == Some(2) || stderr.contains("cannot sync"),
            "{wrong:?}: {stderr}"
        );
    }
}

/// The file under `at` whose name holds `title`.
fn find(at: &Path, title: &str) -> std::path::PathBuf {
    let mut todo = vec![at.to_owned()];
    while let Some(folder) = todo.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path);
            } else if path.file_name().unwrap().to_str().unwrap().contains(title) {
                return path;
            }
        }
    }
    panic!("no file is named {title}");
}
