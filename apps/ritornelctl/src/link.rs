//! `ritornelctl link`: inviting a satellite on a hub, joining a hub from
//! another server, and what each knows of the other. See
//! "Hub and satellites" in docs/internals/linking.md.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use ritornel_client::contract::methods::{LinkInvite as Invite, LinkManage, LinkStatusCall};
use ritornel_client::contract::{
    HubStatus, Id, LinkInvite, LinkInviteParams, LinkManageParams, LinkStatus, NoParams, SecretUrl,
    ServerId, ServerRole, TokenRole,
};
use ritornel_client::local;

use crate::cli::{Error, InviteRole, JoinArgs, LinkCommand};
use crate::server;

fn invite_params(args: &crate::cli::InviteArgs) -> LinkInviteParams {
    let role = match args.role.unwrap_or(InviteRole::Satellite) {
        InviteRole::Satellite => TokenRole::Satellite,
        InviteRole::Personal => TokenRole::Personal,
    };
    LinkInviteParams {
        routes: args.route.clone(),
        role: Some(role),
        ..Default::default()
    }
}

pub(crate) fn link(
    command: &LinkCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        LinkCommand::Invite(args) => {
            let params = invite_params(args);
            let invite = server::ask(&args.server, env, async |client| {
                client.call::<Invite>(&params).await
            })?;
            server::print(&args.server, out, &invite, render_invite)
        }
        LinkCommand::Join(args) => {
            let link = link_of(args, &mut std::io::stdin().lock())?;
            // The hub may be a moment away on the network.
            let managed = server::ask_for(&args.server, env, Some(JOIN_WAIT), async |client| {
                client
                    .call::<LinkManage>(&LinkManageParams::Join {
                        command_id: (ritornel_client::idempotency_key()?).into(),
                        link: SecretUrl::new(link),
                    })
                    .await
            })?;
            server::print(&args.server, out, &managed.link_status, render_status)
        }
        LinkCommand::Unlink(args) => {
            let target = args.target.as_deref();
            let status = server::ask(&args.server, env, async |client| {
                let server_id = match target {
                    None => None,
                    Some(target) => match target.parse::<ServerId>() {
                        Ok(id) => Some(id.into()),
                        Err(_) => {
                            let linked = client.call::<LinkStatusCall>(&NoParams {}).await?;
                            match satellite(&linked, target) {
                                Ok(satellite) => Some(satellite),
                                Err(why) => return Ok(Err(why)),
                            }
                        }
                    },
                };
                let managed = client
                    .call::<LinkManage>(&LinkManageParams::Unlink {
                        command_id: (ritornel_client::idempotency_key()?).into(),
                        server_id: server_id.map(Into::into),
                    })
                    .await?;
                Ok(Ok(managed.link_status))
            })?
            .map_err(Error::Nothing)?;
            server::print(&args.server, out, &status, render_unlinked)
        }
        LinkCommand::Rotate(args) => {
            let managed = server::ask_for(args, env, Some(JOIN_WAIT), async |client| {
                client
                    .call::<LinkManage>(&LinkManageParams::Rotate {
                        command_id: (ritornel_client::idempotency_key()?).into(),
                    })
                    .await
            })?;
            server::print(args, out, &managed.link_status, |status| {
                format!(
                    "The link's token was replaced.\n\n{}",
                    render_status(status)
                )
            })
        }
        LinkCommand::Status(args) => {
            let status = server::ask(args, env, async |client| {
                client.call::<LinkStatusCall>(&NoParams {}).await
            })?;
            server::print(args, out, &status, render_status)
        }
    }
}

/// How long a join may take: the hub is tried at each of its routes.
const JOIN_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The most a link file is read: far more than a link of eight routes.
const MAX_LINK_BYTES: u64 = 64 * 1024;

/// The link to join with: given, or read from the file named, or from
/// `stdin` when that is `-`.
fn link_of(args: &JoinArgs, stdin: &mut dyn BufRead) -> Result<String, Error> {
    let link = match (&args.link, &args.link_file) {
        (Some(link), _) => link.clone(),
        (None, Some(path)) if path == Path::new("-") => first_line(stdin)?,
        (None, Some(path)) => {
            let file = std::fs::File::open(path).map_err(Error::LinkFile)?;
            first_line(&mut BufReader::new(file))?
        }
        (None, None) => String::new(),
    };
    match link.trim() {
        "" => Err(Error::Usage("there is no link to join with")),
        link => Ok(link.to_owned()),
    }
}

/// The first line that says something, so that one pasted at a terminal is
/// taken once it is entered. Empty if there is none.
fn first_line(from: &mut dyn BufRead) -> Result<String, Error> {
    for line in from.take(MAX_LINK_BYTES).lines() {
        let line = line.map_err(Error::LinkFile)?;
        if !line.trim().is_empty() {
            return Ok(line);
        }
    }
    Ok(String::new())
}

/// The satellite whose ASCII case-insensitive name matches `target` (with
/// exact-case tie-break). UUID targets are parsed and passed directly to
/// `link.manage` by the caller so `link unlink <hub-id>` also works on a
/// satellite.
fn satellite(status: &LinkStatus, target: &str) -> Result<Id, &'static str> {
    match server::match_name(&status.satellites, target, |satellite| &satellite.name) {
        server::NameMatch::One(satellite) => Ok(satellite.server_id.into()),
        server::NameMatch::NotFound => {
            Err("no satellite has that name; see `ritornelctl link status`")
        }
        server::NameMatch::Ambiguous => Err("more than one satellite has that name: give its ID"),
    }
}

fn render_invite(invite: &LinkInvite) -> String {
    format!(
        "{}\n\nOn the other server, within ten minutes and once, run this, then paste the link and press Enter:\n  ritornelctl link join --link-file -\n",
        invite.link.expose()
    )
}

/// On a hub, one of its satellites was unlinked; on any other server, which
/// was a satellite, the server itself.
fn render_unlinked(status: &LinkStatus) -> String {
    let what = if status.role == ServerRole::Hub {
        "The satellite is unlinked. Its listens stay.\n"
    } else {
        "This server is no longer linked to its hub. The hub takes its token until it is unlinked \
         there too, with `ritornelctl link unlink <this server>` on the hub.\n"
    };
    format!("{what}\n{}", render_status(status))
}

/// The wake setting, as a person reads it, and whether it holds now.
fn render_awake(status: &LinkStatus) -> String {
    let setting = crate::settings::describe_awake(status.awake);
    let now = if status.kept_awake {
        "kept awake now"
    } else {
        "free to sleep now"
    };
    format!("{setting}; {now}")
}

/// Whether the hub answers, as the satellite last found, and how it last
/// reached it: the route as the link names it and the address it resolved
/// to. Nothing before the satellite has tried.
fn reach(hub: &HubStatus) -> Vec<(&'static str, String)> {
    let mut facts = Vec::new();
    if let Some(route) = &hub.route {
        let label = if hub.answers == Some(true) {
            "Connected via"
        } else {
            "Last reached via"
        };
        facts.push((label, server::safe_text(route)));
    }
    match (hub.answers, &hub.problem) {
        (Some(true), _) => facts.push(("Hub answers", "yes".to_owned())),
        (Some(false), Some(problem)) => {
            facts.push(("Hub answers", format!("no: {}", server::safe_text(problem))))
        }
        (Some(false), None) => facts.push(("Hub answers", "no".to_owned())),
        (None, _) => {}
    }
    facts
}

fn render_status(status: &LinkStatus) -> String {
    let mut text = String::new();
    if let Some(hub) = &status.hub {
        let routes: Vec<String> = hub.routes.iter().map(|r| server::safe_text(r)).collect();
        let mut facts = vec![
            ("Role", "satellite".to_owned()),
            (
                "Hub",
                format!("{} ({})", server::safe_text(&hub.name), hub.server_id),
            ),
            ("Library", hub.library_id.to_string()),
            ("Routes", routes.join(", ")),
        ];
        facts.extend(reach(hub));
        facts.push(("Awake", render_awake(status)));
        text += &server::facts(&facts);
    } else {
        text += &server::facts(&[("Role", status.role.as_str().to_owned())]);
        for satellite in &status.satellites {
            let mut line = format!(
                "{} ({}) — {}",
                server::safe_text(&satellite.name),
                satellite.server_id,
                if satellite.reachable {
                    "reachable"
                } else {
                    "away"
                }
            );
            if let Some(version) = &satellite.version {
                line.push_str(&format!(", v{}", server::safe_text(version)));
            }
            if let Some(last_seen) = satellite.last_seen_at_ms {
                line.push_str(&format!(", last seen {}", crate::lastfm::utc(last_seen)));
            }
            if let Some(problem) = &satellite.audio_problem {
                line.push_str(&format!(" — audio: {}", server::safe_text(problem)));
            }
            text += &server::facts(&[("Satellite", line)]);
        }
    }
    if status.hub.is_none() {
        text += &server::facts(&[("Awake", render_awake(status))]);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub(route: Option<&str>, answers: Option<bool>) -> HubStatus {
        HubStatus {
            server_id: (ritornel_client::contract::Id::from_bytes([1; 16])).into(),
            name: "Studio Mac".to_owned(),
            library_id: (ritornel_client::contract::Id::from_bytes([2; 16])).into(),
            epoch: 1,
            routes: [
                "studio-mac.local:4747",
                "10.0.0.2:4747",
                "studio.example-overlay.net:4747",
            ]
            .map(str::to_owned)
            .to_vec(),
            linked_at_ms: 0,
            answers,
            since_at_ms: None,
            route: route.map(str::to_owned),
            problem: (answers == Some(false)).then(|| "no answer in 4 seconds".to_owned()),
        }
    }

    #[test]
    fn a_satellite_says_how_it_reached_its_hub_and_whether_it_answers() {
        let status = |hub| LinkStatus {
            role: ritornel_client::contract::ServerRole::Satellite,
            hub: Some(hub),
            satellites: Vec::new(),
            awake: ritornel_client::contract::Awake::default(),
            kept_awake: false,
        };
        let via = "studio-mac.local:4747 (192.168.1.20:4747)";
        let text = render_status(&status(hub(Some(via), Some(true))));
        assert!(
            text.contains(&format!("Connected via     {via}\n")),
            "{text}"
        );
        assert!(text.contains("Hub answers       yes\n"), "{text}");

        let text = render_status(&status(hub(Some(via), Some(false))));
        assert!(
            text.contains(&format!("Last reached via  {via}\n")),
            "{text}"
        );
        assert!(
            text.contains("Hub answers       no: no answer in 4 seconds\n"),
            "{text}"
        );

        // Not tried yet, or never reached: no route to speak of.
        let text = render_status(&status(hub(None, None)));
        assert!(!text.contains("via"), "{text}");
        assert!(!text.contains("Hub answers"), "{text}");
        let text = render_status(&status(hub(None, Some(false))));
        assert!(!text.contains("via"), "{text}");
        assert!(
            text.contains("Hub answers       no: no answer in 4 seconds\n"),
            "{text}"
        );
    }

    #[test]
    fn a_link_is_read_from_a_file_or_the_standard_input_and_trimmed() {
        let from = |link_file: &Path, stdin: &str| {
            link_of(
                &JoinArgs {
                    link_file: Some(link_file.to_owned()),
                    ..JoinArgs::default()
                },
                &mut stdin.as_bytes(),
            )
        };
        let stdin = Path::new("-");
        assert_eq!(
            from(stdin, "\r\n  ritornel://a \r\nmore").unwrap(),
            "ritornel://a"
        );
        // Not entered yet, as from a pipe with no newline.
        assert_eq!(from(stdin, "ritornel://a").unwrap(), "ritornel://a");
        assert!(matches!(from(stdin, " \n\n"), Err(Error::Usage(_))));

        let scratch = tempfile::Builder::new()
            .prefix("ritornelctl-link-")
            .tempdir()
            .unwrap();
        let file = scratch.path().join("invite");
        std::fs::write(&file, "\nritornel://b\n\n").unwrap();
        assert_eq!(from(&file, "ritornel://a").unwrap(), "ritornel://b");
        let missing = from(&scratch.path().join("none"), "").unwrap_err();
        assert!(matches!(missing, Error::LinkFile(_)), "{missing}");

        // Given on the command line, nothing is read.
        let given = JoinArgs {
            link: Some(" ritornel://c ".to_owned()),
            ..JoinArgs::default()
        };
        assert_eq!(
            link_of(&given, &mut "ritornel://a".as_bytes()).unwrap(),
            "ritornel://c"
        );
    }

    #[test]
    fn an_invites_hint_keeps_its_secret_out_of_the_command_line() {
        let text = render_invite(&LinkInvite {
            link: SecretUrl::new("ritornel://link/x#secret"),
            expires_at_ms: 0,
        });
        assert!(text.starts_with("ritornel://link/x#secret\n"), "{text}");
        assert!(
            text.contains("  ritornelctl link join --link-file -\n"),
            "{text}"
        );
        assert!(!text.contains("<the link"), "{text}");
    }

    #[test]
    fn a_satellite_is_named_by_a_name_it_alone_has() {
        use ritornel_client::contract::{Awake, SatelliteStatus};
        let satellites = [(1, "Desk"), (2, "Attic"), (3, "Attic")]
            .map(|(id, name)| SatelliteStatus {
                server_id: (Id::from_bytes([id; 16])).into(),
                name: name.to_owned(),
                linked_at_ms: 0,
                permissions: Vec::new(),
                token_role: None,
                reachable: true,
                last_seen_at_ms: None,
                version: None,
                audio_problem: None,
            })
            .to_vec();
        let status = LinkStatus {
            role: ServerRole::Hub,
            hub: None,
            satellites,
            awake: Awake::default(),
            kept_awake: false,
        };
        assert_eq!(satellite(&status, "Desk"), Ok(Id::from_bytes([1; 16])));
        assert_eq!(satellite(&status, "desk"), Ok(Id::from_bytes([1; 16])));
        assert!(
            satellite(&status, "Attic")
                .unwrap_err()
                .contains("more than one")
        );
        assert!(
            satellite(&status, "Cellar")
                .unwrap_err()
                .contains("no satellite")
        );

        let sigma = LinkStatus {
            satellites: [(4, "ΟΣ"), (5, "Οσ")]
                .map(|(byte, name)| SatelliteStatus {
                    server_id: (Id::from_bytes([byte; 16])).into(),
                    name: name.to_owned(),
                    ..status.satellites[0].clone()
                })
                .to_vec(),
            ..status.clone()
        };
        assert!(
            satellite(&sigma, "οσ")
                .unwrap_err()
                .contains("no satellite")
        );
        assert_eq!(satellite(&sigma, "ΟΣ"), Ok(Id::from_bytes([4; 16])));
        assert_eq!(satellite(&sigma, "Οσ"), Ok(Id::from_bytes([5; 16])));

        let circled = LinkStatus {
            satellites: vec![SatelliteStatus {
                server_id: (Id::from_bytes([8; 16])).into(),
                name: "Room \u{2460}".to_owned(),
                ..status.satellites[0].clone()
            }],
            ..status.clone()
        };
        assert!(
            satellite(&circled, "Room 1")
                .unwrap_err()
                .contains("no satellite")
        );
        assert_eq!(
            satellite(&circled, "room \u{2460}"),
            Ok(Id::from_bytes([8; 16]))
        );
        assert!(render_unlinked(&status).contains("The satellite is unlinked"));
        let left = LinkStatus {
            role: ServerRole::Unassigned,
            satellites: Vec::new(),
            ..status
        };
        assert!(render_unlinked(&left).contains("no longer linked to its hub"));
    }

    #[test]
    fn default_invite_explicitly_requests_satellite_role() {
        let params = invite_params(&crate::cli::InviteArgs::default());
        assert_eq!(params.role, Some(TokenRole::Satellite));
        let personal = invite_params(&crate::cli::InviteArgs {
            role: Some(InviteRole::Personal),
            ..Default::default()
        });
        assert_eq!(personal.role, Some(TokenRole::Personal));
    }

    #[test]
    fn link_status_escapes_untrusted_satellite_fields() {
        let status = LinkStatus {
            role: ritornel_client::contract::ServerRole::Hub,
            hub: None,
            satellites: vec![ritornel_client::contract::SatelliteStatus {
                server_id: (ritornel_client::contract::Id::from_bytes([9; 16])).into(),
                name: "sat\x1b[31m\nfake".to_owned(),
                linked_at_ms: 0,
                permissions: Vec::new(),
                token_role: None,
                reachable: true,
                last_seen_at_ms: None,
                version: Some("1.0\u{202e}".to_owned()),
                audio_problem: Some("bad\x1b[2J".to_owned()),
            }],
            awake: ritornel_client::contract::Awake::default(),
            kept_awake: false,
        };
        let text = render_status(&status);
        assert!(!text.contains('\x1b'), "{text}");
        assert!(!text.contains('\u{202e}'), "{text}");
        assert!(text.contains("sat\\u{1b}[31m\\nfake"), "{text}");
        assert!(text.contains("bad\\u{1b}[2J"), "{text}");
    }
}
