//! `ritornelctl album cover`, `artist portrait` and `artist header`: which pictures an
//! album or an artist can show, and which one a listener has it show. See "The
//! chooser" in docs/internals/artwork.md.

use std::fmt::Write as _;
use std::io::Write;

use ritornel_client::contract::methods::{
    ArtworkChoose, ArtworkLook, ArtworkOffersCall, ArtworkUndo,
};
use ritornel_client::contract::{
    ArtistId, ArtworkChoice, ArtworkChooseParams, ArtworkChosen, ArtworkInForce, ArtworkKeyState,
    ArtworkLookParams, ArtworkLookResult, ArtworkOffers, ArtworkOffersParams, ArtworkSubject,
    ArtworkTile, ArtworkTileKind, ArtworkUndoParams, DecisionId,
};
use ritornel_client::{self as client, Client, local};

use crate::album::album_ref;
use crate::cli::{AlbumCoverCommand, ArtistPictureCommand, Error, ServerArgs};
use crate::identification::on_same;
use crate::server::{self, safe_text};

/// The server says in a newer way what it is that shows a picture.
const UNREADABLE: Error =
    Error::Nothing("this version cannot read what the pictures are for; use a newer version");

/// Which picture is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Picture {
    Cover,
    Portrait,
    Header,
}

/// What is to be done about it, with the text that names the album or the artist.
enum Act<'a> {
    Offers(&'a str),
    Look(&'a str),
    Choose(&'a str, &'a str),
    /// The ID of the choice.
    Undo(&'a str),
}

impl Picture {
    fn name(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Portrait => "portrait",
            Self::Header => "header",
        }
    }

    /// The command that is about it.
    fn command(self) -> &'static str {
        match self {
            Self::Cover => "album cover",
            Self::Portrait => "artist portrait",
            Self::Header => "artist header",
        }
    }

    /// Where the subject's own is.
    fn own(self) -> &'static str {
        match self {
            Self::Cover => "the files",
            Self::Portrait | Self::Header => "the picture folder",
        }
    }

    fn of(self, text: &str) -> Result<ArtworkOffersParams, Error> {
        let artist = || {
            let id = text.parse::<ArtistId>();
            id.map_err(|_| Error::Usage("name the artist by their ID"))
        };
        let subject = match self {
            Self::Cover => ArtworkSubject::AlbumCover {
                album: album_ref(text)?,
            },
            Self::Portrait => ArtworkSubject::ArtistPortrait {
                artist_id: artist()?,
            },
            Self::Header => ArtworkSubject::ArtistHeader {
                artist_id: artist()?,
            },
        };
        Ok(ArtworkOffersParams { subject })
    }
}

pub(crate) fn cover(
    command: &AlbumCoverCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (act, server) = match command {
        AlbumCoverCommand::Offers(args) => (Act::Offers(&args.album), &args.server),
        AlbumCoverCommand::Look(args) => (Act::Look(&args.album), &args.server),
        AlbumCoverCommand::Choose(args) => (Act::Choose(&args.album, &args.cover), &args.server),
        AlbumCoverCommand::Undo(args) => (Act::Undo(&args.decision), &args.server),
    };
    act.run(Picture::Cover, server, env, out)
}

pub(crate) fn portrait(
    command: &ArtistPictureCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    artist(Picture::Portrait, command, env, out)
}

pub(crate) fn header(
    command: &ArtistPictureCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    artist(Picture::Header, command, env, out)
}

fn artist(
    picture: Picture,
    command: &ArtistPictureCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (act, server) = match command {
        ArtistPictureCommand::Offers(args) => (Act::Offers(&args.artist), &args.server),
        ArtistPictureCommand::Look(args) => (Act::Look(&args.artist), &args.server),
        ArtistPictureCommand::Choose(args) => {
            (Act::Choose(&args.artist, &args.picture), &args.server)
        }
        ArtistPictureCommand::Undo(args) => (Act::Undo(&args.decision), &args.server),
    };
    act.run(picture, server, env, out)
}

impl Act<'_> {
    fn run(
        self,
        picture: Picture,
        server: &ServerArgs,
        env: local::Env<'_>,
        out: &mut dyn Write,
    ) -> Result<(), Error> {
        match self {
            Self::Offers(of) => offers(picture, of, server, env, out),
            Self::Look(of) => look(picture, of, server, env, out),
            Self::Choose(of, tile) => choose(picture, (of, tile), server, env, out),
            Self::Undo(decision) => undo(decision, server, env, out),
        }
    }
}

/// The pictures as they are now. What is changed by them is only what they show: the
/// server refuses it when they are others by then.
async fn read(
    client: &mut Client,
    of: ArtworkOffersParams,
) -> Result<ArtworkOffers, client::Error> {
    client.call::<ArtworkOffersCall>(&of).await
}

fn offers(
    picture: Picture,
    of: &str,
    server: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let of = picture.of(of)?;
    let offers = server::ask(server, env, async |client| read(client, of).await)?;
    server::print(server, out, &offers, |offers| render(picture, offers))
}

fn look(
    picture: Picture,
    text: &str,
    server: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let of = picture.of(text)?;
    let done = server::ask(server, env, async |client| {
        let Some(&target) = read(client, of).await?.target.known() else {
            return Ok(None);
        };
        let params = ArtworkLookParams {
            command_id: client::idempotency_key()?.into(),
            target,
        };
        client.call::<ArtworkLook>(&params).await.map(Some)
    })?;
    let done = done.ok_or(UNREADABLE)?;
    server::print(server, out, &done, |done: &ArtworkLookResult| {
        if done.looking {
            let (command, on) = (picture.command(), on_same(server));
            format!("Looking. See: ritornelctl {command} offers {text}{on}\n")
        } else {
            let name = picture.name();
            format!("Nobody has anything more to say about this {name} now.\n")
        }
    })
}

fn choose(
    picture: Picture,
    (of, tile): (&str, &str),
    server: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let of = picture.of(of)?;
    let choice = match tile {
        "none" => ArtworkChoice::None {},
        "automatic" => ArtworkChoice::Automatic {},
        tile => ArtworkChoice::Tile {
            tile_id: tile.to_owned(),
        },
    };
    let done = server::ask(server, env, async |client| {
        let ArtworkOffers { target, seen, .. } = read(client, of).await?;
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
    server::print(server, out, &done, |done: &ArtworkChosen| {
        let (command, decision) = (picture.command(), done.decision_id);
        let on = on_same(server);
        format!("Chosen.\nUndo: ritornelctl {command} undo {decision}{on}\n")
    })
}

fn undo(
    decision: &str,
    server: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let decision_id: DecisionId = decision
        .parse()
        .map_err(|_| Error::Usage("name the choice by its ID, as `choose` gave it"))?;
    let done = server::ask(server, env, async |client| {
        let params = ArtworkUndoParams {
            command_id: client::idempotency_key()?.into(),
            decision_id,
        };
        client.call::<ArtworkUndo>(&params).await
    })?;
    server::print(server, out, &done, |_| {
        format!("Undid choice {decision_id}.\n")
    })
}

fn render(picture: Picture, offers: &ArtworkOffers) -> String {
    let name = picture.name();
    let mut text = match &offers.in_force {
        ArtworkInForce::Own => format!("Shows the one of {}.\n", picture.own()),
        ArtworkInForce::Automatic if offers.tiles.iter().any(|tile| tile.is_automatic) => {
            format!("Shows the first {name} that was found.\n")
        }
        ArtworkInForce::Automatic => format!("Shows no {name}, as none was found.\n"),
        ArtworkInForce::Picked => format!("Shows the {name} that you chose.\n"),
        ArtworkInForce::None => format!("Shows no {name}, as you chose.\n"),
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
        text.push_str(&tile(picture, of));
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

fn tile(picture: Picture, tile: &ArtworkTile) -> String {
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
        said.push(picture.own().to_owned());
    }
    said.push(match (tile.width, tile.height) {
        (Some(width), Some(height)) => format!("{width} x {height}"),
        _ => "not downloaded".to_owned(),
    });
    for (is_so, what) in [(tile.is_automatic, "automatic"), (tile.is_chosen, "chosen")] {
        if is_so {
            said.push(what.to_owned());
        }
    }
    let mut text = format!("{}  {}\n", safe_text(&tile.tile_id), said.join(", "));
    for source in &tile.sources {
        if let Some(line) = &source.credit {
            let url = source.credit_url.as_deref();
            let url = url.map(|url| format!(" {}", safe_text(url)));
            let _ = writeln!(text, "    {}{}", safe_text(line), url.unwrap_or_default());
        }
    }
    text
}

fn state(state: &ArtworkKeyState) -> String {
    let said = match state {
        ArtworkKeyState::NotAsked => "not asked",
        ArtworkKeyState::Asking => "asked now",
        ArtworkKeyState::There => "has one",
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
                    "isAutomatic": true, "isChosen": false},
                {"tileId": "a1", "kind": "found", "sources": [
                    {"key": "tin", "name": "Tin", "editionUnsure": true},
                    {"key": "wax", "name": "Wax\u{1b}[2J", "editionUnsure": false,
                        "credit": "Data by Wax", "creditUrl": "https://wax.example/1"}],
                    "isAutomatic": false, "isChosen": true},
            ],
            "keys": [{"source": "tin", "name": "Tin", "askedBy": "release_group", "state": "there"},
                {"source": "wax", "name": "Wax", "askedBy": "names", "state": "not_now"}],
            "inForce": "picked", "pickState": "off", "libraryRevision": 5,
        });
        let shown = render(Picture::Cover, &serde_json::from_value(offers).unwrap());
        let wax = safe_text("Wax\u{1b}[2J");
        let expected = format!(
            "Shows the cover that you chose.\n\
             The server does not have that picture: not asked, as the settings say.\n\n\
             own  the files, 500 x 490, automatic\n\
             a1  Tin (may be another edition's), {wax}, not downloaded, chosen\n    \
             Data by Wax https://wax.example/1\n\n\
             Tin, by release group: has one\n\
             Wax, by names: cannot say now, and is asked again later\n"
        );
        assert_eq!(shown, expected);
    }

    #[test]
    fn credit_without_a_link_ends_with_its_line() {
        let offers = json!({
            "target": {"type": "artist_portrait",
                "artistId": "artist_00000000000070008000000000000001"},
            "seen": "s",
            "tiles": [
                {"tileId": "own", "kind": "own", "sources": [], "width": 500, "height": 490,
                    "isAutomatic": true, "isChosen": false},
                {"tileId": "a1", "kind": "found", "width": 400, "height": 400, "sources": [
                    {"key": "tin", "name": "Tin", "editionUnsure": false, "credit": "Tin"}],
                    "isAutomatic": false, "isChosen": false},
            ],
            "keys": [{"source": "tin", "name": "Tin", "askedBy": "linked_artist",
                "state": "not_there"}],
            "inForce": "own", "libraryRevision": 5,
        });
        let shown = render(Picture::Portrait, &serde_json::from_value(offers).unwrap());
        let expected = "Shows the one of the picture folder.\n\n\
             own  the picture folder, 500 x 490, automatic\n\
             a1  Tin, 400 x 400\n    Tin\n\n\
             Tin, by linked artist: has none\n";
        assert_eq!(shown, expected);
    }
}
