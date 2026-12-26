//! `ritornelctl album cover`: which covers an album can show, and which one a
//! listener has it show. See "The chooser" in docs/internals/artwork.md.

use std::fmt::Write as _;
use std::io::Write;

use ritornel_client::contract::methods::{
    ArtworkChoose, ArtworkLook, ArtworkOffersCall, ArtworkUndo,
};
use ritornel_client::contract::{
    ArtworkChoice, ArtworkChooseParams, ArtworkChosen, ArtworkInForce, ArtworkKeyState,
    ArtworkLookParams, ArtworkLookResult, ArtworkOffers, ArtworkOffersParams, ArtworkSubject,
    ArtworkTile, ArtworkTileKind, ArtworkUndoParams, DecisionId,
};
use ritornel_client::{self as client, Client, local};

use crate::album::album_ref;
use crate::cli::{AlbumCoverCommand, CoverArgs, CoverChooseArgs, CoverUndoArgs, Error};
use crate::identification::on_same;
use crate::server::{self, safe_text};

/// The server says in a newer way what it is that shows a cover.
const UNREADABLE: Error =
    Error::Nothing("this version cannot read what the covers are for; use a newer version");

pub(crate) fn cover(
    command: &AlbumCoverCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        AlbumCoverCommand::Offers(args) => offers(args, env, out),
        AlbumCoverCommand::Look(args) => look(args, env, out),
        AlbumCoverCommand::Choose(args) => choose(args, env, out),
        AlbumCoverCommand::Undo(args) => undo(args, env, out),
    }
}

/// The covers of the album as they are now. What is changed by them is only what they
/// show: the server refuses it when they are others by then.
async fn read(
    client: &mut Client,
    album: ArtworkOffersParams,
) -> Result<ArtworkOffers, client::Error> {
    client.call::<ArtworkOffersCall>(&album).await
}

fn album(text: &str) -> Result<ArtworkOffersParams, Error> {
    let album = album_ref(text)?;
    Ok(ArtworkOffersParams {
        subject: ArtworkSubject::AlbumCover { album },
    })
}

fn offers(args: &CoverArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let album = album(&args.album)?;
    let offers = server::ask(&args.server, env, async |client| read(client, album).await)?;
    server::print(&args.server, out, &offers, render)
}

fn look(args: &CoverArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let album = album(&args.album)?;
    let done = server::ask(&args.server, env, async |client| {
        let Some(&target) = read(client, album).await?.target.known() else {
            return Ok(None);
        };
        let params = ArtworkLookParams {
            command_id: client::idempotency_key()?.into(),
            target,
        };
        client.call::<ArtworkLook>(&params).await.map(Some)
    })?;
    let done = done.ok_or(UNREADABLE)?;
    server::print(&args.server, out, &done, |done: &ArtworkLookResult| {
        if done.looking {
            let (album, on) = (&args.album, on_same(&args.server));
            format!("Looking. See: ritornelctl album cover offers {album}{on}\n")
        } else {
            "Nobody has anything more to say about this album's covers now.\n".to_owned()
        }
    })
}

fn choose(args: &CoverChooseArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let album = album(&args.album)?;
    let choice = match args.cover.as_str() {
        "none" => ArtworkChoice::None {},
        "automatic" => ArtworkChoice::Automatic {},
        tile => ArtworkChoice::Tile {
            tile_id: tile.to_owned(),
        },
    };
    let done = server::ask(&args.server, env, async |client| {
        let ArtworkOffers { target, seen, .. } = read(client, album).await?;
        let Some(&target) = target.known() else {
            return Ok(None);
        };
        let params = ArtworkChooseParams {
            command_id: client::idempotency_key()?.into(),
            target,
            seen,
            choice,
        };
        client.call::<ArtworkChoose>(&params).await.map(Some)
    })?;
    let done = done.ok_or(UNREADABLE)?;
    server::print(&args.server, out, &done, |done: &ArtworkChosen| {
        let (decision, on) = (done.decision_id, on_same(&args.server));
        format!("Chosen.\nUndo: ritornelctl album cover undo {decision}{on}\n")
    })
}

fn undo(args: &CoverUndoArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let decision_id: DecisionId = args
        .decision
        .parse()
        .map_err(|_| Error::Usage("name the choice by its ID, as `album cover choose` gave it"))?;
    let done = server::ask(&args.server, env, async |client| {
        let params = ArtworkUndoParams {
            command_id: client::idempotency_key()?.into(),
            decision_id,
        };
        client.call::<ArtworkUndo>(&params).await
    })?;
    server::print(&args.server, out, &done, |_| {
        format!("Undid choice {decision_id}.\n")
    })
}

fn render(offers: &ArtworkOffers) -> String {
    let mut text = match &offers.in_force {
        ArtworkInForce::Own => "Shows the art of its files.\n".to_owned(),
        ArtworkInForce::Automatic if offers.tiles.iter().any(|tile| tile.is_automatic) => {
            "Shows the first cover that was found.\n".to_owned()
        }
        ArtworkInForce::Automatic => "Shows no cover, as none was found.\n".to_owned(),
        ArtworkInForce::Picked => "Shows the cover that you chose.\n".to_owned(),
        ArtworkInForce::None => "Shows no cover, as you chose.\n".to_owned(),
        ArtworkInForce::Unrecognized(word) => format!("Shows: {}\n", safe_text(word)),
    };
    if let Some(why) = &offers.pick_state {
        let _ = writeln!(
            text,
            "The server does not have that picture: {}.",
            state(why)
        );
    }
    if let Some(decision) = offers.decision_id {
        let _ = writeln!(text, "Choice: {decision}");
    }
    if !offers.tiles.is_empty() {
        text.push('\n');
    }
    for of in &offers.tiles {
        text.push_str(&tile(of));
    }
    if !offers.keys.is_empty() {
        text.push('\n');
    }
    for key in &offers.keys {
        let asked_by = safe_text(&key.asked_by).replace('_', " ");
        let name = safe_text(&key.name);
        let _ = writeln!(text, "{name}, by {asked_by}: {}", state(&key.state));
    }
    text
}

fn tile(tile: &ArtworkTile) -> String {
    let sources = tile.sources.iter().map(|source| {
        let unsure = if source.edition_unsure {
            " (may be another edition's)"
        } else {
            ""
        };
        format!("{}{unsure}", safe_text(&source.name))
    });
    let mut said: Vec<String> = sources.collect();
    if tile.kind == ArtworkTileKind::Own {
        said.push("the files".to_owned());
    }
    said.push(match (tile.width, tile.height) {
        (Some(width), Some(height)) => format!("{width} x {height}"),
        _ => "not downloaded".to_owned(),
    });
    for (is_so, what) in [
        (tile.cassette_only, "a cassette's"),
        (tile.is_automatic, "automatic"),
        (tile.is_chosen, "chosen"),
    ] {
        if is_so {
            said.push(what.to_owned());
        }
    }
    let mut text = format!("{}  {}\n", safe_text(&tile.tile_id), said.join(", "));
    for source in &tile.sources {
        if let Some(line) = &source.credit {
            let url = source.credit_url.as_deref().unwrap_or_default();
            let _ = writeln!(text, "    {} {}", safe_text(line), safe_text(url));
        }
    }
    text
}

fn state(state: &ArtworkKeyState) -> String {
    let said = match state {
        ArtworkKeyState::NotAsked => "not asked",
        ArtworkKeyState::Asking => "asked now",
        ArtworkKeyState::There => "has a cover",
        ArtworkKeyState::NotThere => "has none",
        ArtworkKeyState::NotNow => "cannot say now, and is asked again later",
        ArtworkKeyState::Off => "not asked, as the settings say",
        ArtworkKeyState::NoToken => "not asked without a token of yours",
        ArtworkKeyState::TokenRefused => "refuses your token",
        ArtworkKeyState::Unrecognized(word) => return safe_text(word),
    };
    said.to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn covers_are_listed_with_their_sources() {
        let offers = json!({
            "target": {"type": "album_cover",
                "releaseId": "release_00000000000070008000000000000001"},
            "seen": "s",
            "tiles": [
                {"tileId": "own", "kind": "own", "sources": [], "width": 500, "height": 490,
                    "imageId": "image_00000000000070008000000000000002",
                    "cassetteOnly": false, "isAutomatic": true, "isChosen": false},
                {"tileId": "a1", "kind": "found", "sources": [
                    {"key": "tin", "name": "Tin", "editionUnsure": true},
                    {"key": "wax", "name": "Wax\u{1b}[2J", "editionUnsure": false,
                        "credit": "Data by Wax", "creditUrl": "https://wax.example/1"}],
                    "cassetteOnly": true, "isAutomatic": false, "isChosen": true},
            ],
            "keys": [{"source": "tin", "name": "Tin", "askedBy": "release_group", "state": "there"},
                {"source": "wax", "name": "Wax", "askedBy": "names", "state": "not_now"}],
            "inForce": "picked", "pickState": "off", "libraryRevision": 5,
        });
        let shown = render(&serde_json::from_value(offers).unwrap());
        let wax = safe_text("Wax\u{1b}[2J");
        let expected = format!(
            "Shows the cover that you chose.\n\
             The server does not have that picture: not asked, as the settings say.\n\n\
             own  the files, 500 x 490, automatic\n\
             a1  Tin (may be another edition's), {wax}, not downloaded, a cassette's, chosen\n    \
             Data by Wax https://wax.example/1\n\n\
             Tin, by release group: has a cover\n\
             Wax, by names: cannot say now, and is asked again later\n"
        );
        assert_eq!(shown, expected);
    }
}
