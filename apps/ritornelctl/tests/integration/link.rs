//! The real `ritornelctl` linking two real servers: the invite read from a
//! file or the standard input, the link's token replaced, and the link ended
//! from either side. See "Hub and satellites" in docs/internals/linking.md.

use std::path::Path;
use std::process::Stdio;

use ritornel_client::contract::local::{SERVER_JSON, ServerJson};

use super::support::Server;
use super::support::{
    Scratch, json, null_output_command, ok, ritornelctl, ritornelctl_command, run_on,
};

fn start(data_dir: &Path, name: &str) -> Server {
    Server::start_command(
        null_output_command(data_dir, &[("RITORNEL_NAME", name)]),
        false,
    )
}

#[test]
fn an_invite_is_read_from_a_file_or_the_standard_input_and_a_link_is_replaced_and_ended() {
    let scratch = Scratch::new("ritornelctl-link-");
    let hub = scratch.data_dir();
    let desk = scratch.0.join("desk");
    let _hub_server = start(&hub, "Hub");
    let _desk_server = start(&desk, "Desk");
    ok(&hub, &["library", "create"]);
    let named: ServerJson =
        serde_json::from_slice(&std::fs::read(hub.join(SERVER_JSON)).unwrap()).unwrap();
    let route = named.endpoint.to_string();
    let file = scratch.0.join("invite");
    // The invite is kept as it is printed: the link, and what to do with it,
    // which does not put its secret on a command line.
    let invite = || {
        let printed = ok(&hub, &["link", "invite", "--route", &route]);
        assert!(printed.contains("ritornelctl link join --link-file -\n"));
        assert_eq!(printed.matches("ritornel://").count(), 1, "{printed}");
        std::fs::write(&file, printed).unwrap();
    };

    // Not both, and not neither.
    invite();
    let file_arg = file.to_str().unwrap();
    for wrong in [
        &["link", "join"][..],
        &["link", "join", "ritornel://link/x", "--link-file", file_arg],
    ] {
        assert_eq!(ritornelctl(&desk, wrong).0, Some(2));
    }

    let joined = json(&desk, &["link", "join", "--link-file", file_arg]);
    assert_eq!(joined["role"], "satellite");
    let replaced = ok(&desk, &["link", "rotate"]);
    assert!(replaced.contains("token was replaced"), "{replaced}");

    // Unlinked on the hub, by name, and joined again from standard input.
    let (code, _, stderr) = ritornelctl(&hub, &["link", "unlink", "Attic"]);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("no satellite has that name"), "{stderr}");
    let unlinked = json(&hub, &["link", "unlink", "Desk"]);
    assert_eq!(unlinked["satellites"].as_array().unwrap().len(), 0);
    invite();
    let mut join = ritornelctl_command(&["link", "join", "--link-file", "-"]);
    join.arg("--data-dir").arg(&desk);
    let ended = run_on(join, Stdio::from(std::fs::File::open(&file).unwrap()));
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);

    // Unlinked on the hub by satellite ID, then re-joined.
    let desk_id = json(&hub, &["link", "status"])["satellites"][0]["serverId"]
        .as_str()
        .unwrap()
        .to_owned();
    let unlinked_by_id = json(&hub, &["link", "unlink", &desk_id]);
    assert_eq!(unlinked_by_id["satellites"].as_array().unwrap().len(), 0);
    invite();
    let mut rejoin = ritornelctl_command(&["link", "join", "--link-file", "-"]);
    rejoin.arg("--data-dir").arg(&desk);
    let ended = run_on(rejoin, Stdio::from(std::fs::File::open(&file).unwrap()));
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);

    // Unlinked on the satellite, and joined with the link itself.
    let hub_id = json(&desk, &["link", "status"])["hub"]["serverId"].clone();
    let (code, _, stderr) = ritornelctl(&desk, &["link", "unlink", "Hub"]);
    assert_ne!(code, Some(0), "{stderr}");
    // By its hub's ID, or with nothing named, it is its own link that ends.
    let text = ok(&desk, &["link", "unlink", hub_id.as_str().unwrap()]);
    assert!(text.contains("no longer linked"), "{text}");
    assert_eq!(json(&desk, &["link", "status"])["role"], "unassigned");
    let (code, _, stderr) = ritornelctl(&desk, &["link", "unlink"]);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("linked to no hub"), "{stderr}");
    invite();
    let printed = std::fs::read_to_string(&file).unwrap();
    let link = printed.lines().next().unwrap();
    let joined = json(&desk, &["link", "join", link]);
    assert_eq!(joined["role"], "satellite");
}
