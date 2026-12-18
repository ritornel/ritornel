//! `ritornelctl players`: the players `--on` names, and what each does. See
//! "Player presence" in docs/internals/contract.md.

use std::io::Write;

use ritornel_client::contract::methods::PlayersListCall;
use ritornel_client::contract::{
    NoParams, OutputProblem, OutputProblemReason, PlaybackStatus, PlayerInfo, PlayerKind,
    PlayersList,
};
use ritornel_client::local;

use crate::cli::{Error, ServerArgs};
use crate::playback::taken_over;
use crate::server;

pub(crate) fn players(
    args: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let list = server::ask(args, env, async |client| {
        client.call::<PlayersListCall>(&NoParams {}).await
    })?;
    server::print(args, out, &list, render)
}

/// The players, one a line: its name, what drives it and what it does.
fn render(list: &PlayersList) -> String {
    if list.players.is_empty() {
        return "There are no players.\n".to_owned();
    }
    let names: Vec<String> = list
        .players
        .iter()
        .map(|player| server::safe_text(&player.name))
        .collect();
    let width = names
        .iter()
        .map(|name| server::display_width(name))
        .max()
        .unwrap_or(0);
    names
        .iter()
        .zip(&list.players)
        .map(|(name, player)| {
            let kind = server::safe_text(match &player.kind {
                PlayerKind::Server if player.is_local => "this server",
                PlayerKind::Server => "server",
                PlayerKind::External => "external",
                PlayerKind::Unrecognized(word) => word,
            });
            format!(
                "{}  {}  {}\n",
                server::pad_right(name, width),
                server::pad_right(&kind, 11),
                doing(player)
            )
        })
        .collect()
}

/// What a player does, what is wrong with it, and whether its volume is
/// fixed.
fn doing(player: &PlayerInfo) -> String {
    let problem = player
        .output
        .as_ref()
        .and_then(|output| output.problem.as_ref());
    let mut parts = Vec::new();
    if player.reachable {
        parts.extend(problem.map(wrong));
        // What took it over is not said twice.
        let said = problem
            .filter(|problem| problem.reason == Some(OutputProblemReason::TakenOver))
            .and_then(|problem| problem.source.as_deref().map(str::trim));
        if let Some(source) = in_use_by(player)
            && said != Some(source)
        {
            let in_use = if parts.is_empty() { "In" } else { "in" };
            parts.push(format!("{in_use} use by {}", server::safe_text(source)));
        }
        if parts.is_empty() {
            parts.push(status(player));
        }
    } else {
        parts.push(format!(
            "Away since {}",
            crate::lastfm::utc(player.since_at_ms)
        ));
    }
    if player.fixed_volume {
        parts.push("fixed volume".to_owned());
    }
    parts.join(", ")
}

/// What an external player plays instead of Ritornel's music.
fn in_use_by(player: &PlayerInfo) -> Option<&str> {
    let playing = matches!(
        player.status,
        Some(PlaybackStatus::Playing | PlaybackStatus::Buffering)
    );
    let source = player.external_source.as_deref()?.trim();
    (player.kind == PlayerKind::External && !playing && !source.is_empty()).then_some(source)
}

fn status(player: &PlayerInfo) -> String {
    let status = match player.status {
        Some(PlaybackStatus::Playing) => "Playing",
        Some(PlaybackStatus::Buffering) => "Buffering",
        Some(PlaybackStatus::Paused) => "Paused",
        Some(PlaybackStatus::Stopped) | None => return "Stopped".to_owned(),
    };
    match player.title.as_deref() {
        Some(title) if !title.is_empty() => format!("{status}: {}", server::safe_text(title)),
        _ => status.to_owned(),
    }
}

fn wrong(problem: &OutputProblem) -> String {
    let what = match problem.reason {
        Some(OutputProblemReason::TakenOver) => taken_over(problem),
        Some(OutputProblemReason::Unreachable) => "unreachable".to_owned(),
        Some(OutputProblemReason::Lost) | None => "not working".to_owned(),
    };
    let mut chars = what.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::{Id, OutputInfo, OutputMode};

    use super::*;

    fn player(name: &str, kind: PlayerKind) -> PlayerInfo {
        PlayerInfo {
            player_id: (Id::from_bytes([1; 16])).into(),
            name: name.to_owned(),
            kind,
            server_id: (Id::from_bytes([2; 16])).into(),
            is_local: false,
            reachable: true,
            since_at_ms: 1_794_776_400_000,
            status: Some(PlaybackStatus::Stopped),
            title: None,
            output: None,
            fixed_volume: false,
            external_source: None,
        }
    }

    fn external() -> PlayerInfo {
        player("Living Room", PlayerKind::External)
    }

    #[test]
    fn unknown_kind_is_shown_escaped_and_never_in_use() {
        let radio = PlayerInfo {
            external_source: Some("FM".to_owned()),
            ..player("Radio", PlayerKind::parse("ra\u{1b}dio"))
        };
        assert_eq!(in_use_by(&radio), None);
        let list = PlayersList {
            players: vec![radio],
        };
        let said = render(&list);
        assert!(said.starts_with("Radio  ra\\u{1b}dio"), "{said}");
        let mut out = Vec::new();
        server::write_output(true, &mut out, &list, render).unwrap();
        let kept: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(kept["players"][0]["kind"], "ra\u{1b}dio");
    }

    #[test]
    fn each_player_is_a_line_with_its_kind_and_what_it_does() {
        assert_eq!(
            render(&PlayersList { players: vec![] }),
            "There are no players.\n"
        );
        let list = PlayersList {
            players: vec![
                PlayerInfo {
                    is_local: true,
                    status: Some(PlaybackStatus::Playing),
                    title: Some("Nightjar".to_owned()),
                    ..player("Workbench", PlayerKind::Server)
                },
                PlayerInfo {
                    reachable: false,
                    status: None,
                    ..player("Desk\x1b[2J", PlayerKind::Server)
                },
                PlayerInfo {
                    fixed_volume: true,
                    external_source: Some(" AirPlay ".to_owned()),
                    ..external()
                },
                player("Porch", PlayerKind::External),
            ],
        };
        assert_eq!(
            render(&list),
            "Workbench      this server  Playing: Nightjar\n\
             Desk\\u{1b}[2J  server       Away since 2026-11-15 21:00 UTC\n\
             Living Room    external     In use by AirPlay, fixed volume\n\
             Porch          external     Stopped\n"
        );
    }

    #[test]
    fn what_else_a_player_is_in_use_by_is_said_while_it_plays_nothing_of_ritornel_s() {
        let mut row = PlayerInfo {
            external_source: Some("AirPlay".to_owned()),
            status: Some(PlaybackStatus::Playing),
            title: Some("Nightjar".to_owned()),
            ..external()
        };
        assert_eq!(doing(&row), "Playing: Nightjar");
        row.status = Some(PlaybackStatus::Paused);
        assert_eq!(doing(&row), "In use by AirPlay");
        row.external_source = Some(" ".to_owned());
        assert_eq!(doing(&row), "Paused: Nightjar");
        // Nor is it said of a server.
        row.kind = PlayerKind::Server;
        row.external_source = Some("AirPlay".to_owned());
        assert_eq!(doing(&row), "Paused: Nightjar");
    }

    #[test]
    fn a_player_s_problem_says_which_it_is() {
        let says = |reason, source: Option<&str>, in_use: Option<&str>| {
            doing(&PlayerInfo {
                status: Some(PlaybackStatus::Paused),
                output: Some(OutputInfo {
                    name: "Living Room".to_owned(),
                    mode: OutputMode::Direct,
                    sample_rate_hz: 0,
                    channels: 2,
                    problem: Some(OutputProblem {
                        began_at_ms: 0,
                        detail: "it stopped".to_owned(),
                        reason,
                        source: source.map(str::to_owned),
                    }),
                }),
                external_source: in_use.map(str::to_owned),
                ..external()
            })
        };
        use OutputProblemReason::{Lost, TakenOver, Unreachable};
        assert_eq!(
            says(Some(TakenOver), Some("AirPlay"), None),
            "Taken over by AirPlay"
        );
        assert_eq!(says(Some(TakenOver), Some(" "), None), "Taken over");
        assert_eq!(
            says(Some(TakenOver), Some("AirPlay"), Some("AirPlay")),
            "Taken over by AirPlay"
        );
        assert_eq!(
            says(Some(TakenOver), Some("AirPlay"), Some("Spotify")),
            "Taken over by AirPlay, in use by Spotify"
        );
        assert_eq!(
            says(Some(TakenOver), Some(" AirPlay "), Some("AirPlay\n")),
            "Taken over by AirPlay"
        );
        // Only what took it over is left out, not another problem's source.
        for (reason, what) in [
            (Some(Unreachable), "Unreachable"),
            (Some(Lost), "Not working"),
            (None, "Not working"),
        ] {
            assert_eq!(
                says(reason, Some("AirPlay"), Some("AirPlay")),
                format!("{what}, in use by AirPlay")
            );
        }
        assert_eq!(says(Some(Unreachable), None, None), "Unreachable");
        assert_eq!(says(Some(Lost), None, None), "Not working");
        assert_eq!(says(None, None, None), "Not working");
    }

    #[test]
    fn player_columns_align_cjk_and_combining_names_by_display_width() {
        let list = PlayersList {
            players: vec![
                PlayerInfo {
                    name: "東京".to_owned(),
                    ..external()
                },
                PlayerInfo {
                    name: "Desk".to_owned(),
                    ..external()
                },
                PlayerInfo {
                    name: "Cafe\u{0301}".to_owned(),
                    ..external()
                },
            ],
        };
        let rendered = render(&list);
        let cols: Vec<usize> = rendered
            .lines()
            .map(|line| {
                let before = line.split("external").next().unwrap();
                server::display_width(before)
            })
            .collect();
        assert_eq!(cols, vec![6, 6, 6], "{rendered}");
    }
}
