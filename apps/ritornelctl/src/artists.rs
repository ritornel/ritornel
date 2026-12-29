//! `ritornelctl images import <folder>`: takes each artist's portrait
//! from a picture folder, as `scan` takes music from a folder. See "Catalog
//! projection and displayed metadata" in docs/internals/identity.md.
//!
//! The folder becomes a named root on the server, which only ever reads
//! it. Running it again takes what the folder chooses now, and drops what
//! it no longer chooses.
//!
//! `ritornelctl artist show <artist>` shows an artist with their other names.

use std::io::Write;
use std::time::Duration;

use ritornel_client::contract::methods::{ArtistsGet, ImagesImport};
use ritornel_client::contract::{ArtistGetParams, ArtistPage, ImagesImported, ImportImagesParams};
use ritornel_client::local;

use crate::cli::{ArtistPictureArgs, Error, PicturesArgs};
use crate::server;

/// How long the import may take: it reads every portrait the folder chose.
const IMPORT_WAIT: Duration = Duration::from_secs(300);

pub(crate) fn pictures(
    args: &PicturesArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    // The server is given the folder's real path, as `scan` gives it.
    let folder = std::fs::canonicalize(&args.folder).map_err(Error::ImageFolder)?;
    let (Some(path), true) = (folder.to_str(), folder.is_dir()) else {
        return Err(Error::Usage(
            "images import needs a folder whose path is UTF-8",
        ));
    };
    let name = match &args.name {
        Some(name) => name.clone(),
        None => folder
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("artists")
            .to_owned(),
    };
    let key = ritornel_client::idempotency_key()?;
    let params = ImportImagesParams {
        command_id: key.into(),
        name,
        path: path.to_owned(),
    };
    let imported = server::ask_for(&args.server, env, Some(IMPORT_WAIT), async |client| {
        client.call::<ImagesImport>(&params).await
    })?;
    server::print(&args.server, out, &imported, render)
}

pub(crate) fn show(
    args: &ArtistPictureArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let artist_id = args.artist.parse();
    let artist_id = artist_id.map_err(|_| Error::Usage("name the artist by their ID"))?;
    let page = server::ask(&args.server, env, async |client| {
        let params = ArtistGetParams { artist_id };
        client.call::<ArtistsGet>(&params).await
    })?;
    server::print(&args.server, out, &page, render_artist)
}

fn render_artist(page: &ArtistPage) -> String {
    let artist = &page.artist;
    let mut text = server::facts(&[
        ("Artist", server::safe_or(artist.name.as_deref(), "no name")),
        ("ID", artist.artist_id.to_string()),
        ("Albums", artist.album_count.to_string()),
        ("Songs", artist.track_count.to_string()),
    ]);
    if !page.also_tagged_as.is_empty() {
        text.push_str("\nAlso tagged as:\n");
        for alias in &page.also_tagged_as {
            let name = server::safe_text(&alias.name);
            text.push_str(&format!("  {}  {name}\n", alias.artist_id));
        }
        text.push_str(&format!(
            "`ritornelctl curation keep-apart {} <id>` keeps one separate.\n",
            artist.artist_id
        ));
    }
    text
}

fn render(imported: &ImagesImported) -> String {
    server::facts(&[
        ("Artists", imported.artists.to_string()),
        ("By MusicBrainz ID", imported.by_mbid.to_string()),
        ("By name", imported.by_name.to_string()),
        ("No portrait", imported.without.to_string()),
        ("Unreadable", imported.unreadable.to_string()),
        ("Dropped", imported.dropped.to_string()),
        ("Names alike", imported.ambiguous.to_string()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_client::contract::{Id, Receipt};

    #[test]
    fn artist_is_shown_with_other_names_to_keep_separate() {
        let id = |byte: u8| ritornel_client::contract::ArtistId::from(Id::from_bytes([byte; 16]));
        let mut page: ArtistPage = serde_json::from_value(serde_json::json!({
            "artistId": id(1), "name": "The Moss Trio", "albumCount": 2, "trackCount": 9,
            "portrait": false, "libraryRevision": 9, "catalogRevision": 8,
            "alsoTaggedAs": [{"artistId": id(2), "name": "Moss\nTrio"}],
        }))
        .unwrap();
        let shown = render_artist(&page);
        assert!(shown.contains(&format!("Also tagged as:\n  {}  Moss\\nTrio\n", id(2))));
        assert!(shown.contains(&format!("curation keep-apart {} <id>", id(1))));
        page.also_tagged_as.clear();
        assert!(!render_artist(&page).contains("Also tagged"));
    }

    #[test]
    fn what_was_imported_is_one_fact_a_line() {
        let imported = ImagesImported {
            receipt: Receipt::done((Id::from_bytes([1; 16])).into(), Some(4)),
            artists: 487,
            by_mbid: 380,
            by_name: 20,
            without: 87,
            unreadable: 1,
            dropped: 2,
            ambiguous: 3,
        };
        assert_eq!(
            render(&imported),
            "Artists           487\n\
             By MusicBrainz ID 380\n\
             By name           20\n\
             No portrait       87\n\
             Unreadable        1\n\
             Dropped           2\n\
             Names alike       3\n"
        );
    }
}
