//! Shows a corrected title of a song or a track at once, before the library is resolved.
//!
//! Such a title decides nothing about which file is what, so what the resolver will show
//! is known without it. The library is resolved all the same, and that alone decides:
//! this leaves `catalog_revision` ahead of `projected_catalog_revision`, as any change that
//! is still to be resolved does, so neither a crash nor a stop loses it.

use std::collections::BTreeSet;

use ritornel_domain::catalog::title_of;
use ritornel_domain::key::{RecordingKey, TrackKey};
use ritornel_domain::library::{Item, Kind, MetadataEdit, Resolution};
use ritornel_store::{CatalogDurableDelta, Id, InvalidationSet};
use rusqlite::{Connection, OptionalExtension};

use super::resident::{Shown, load_files};
use super::{ProjectedWrite, watermarks};
use crate::curation_store::entity_id_by_public;
use crate::list::fold::{filed_text, fold};
use crate::{Catalog, Error, WriteRequest, Written};

/// The method of a commit that shows titles alone. A catalog that waits since such a one
/// shows all that was changed.
pub(super) const METHOD: &str = "catalog.title";

/// The field that is shown ahead.
pub(crate) const TITLE: &str = "title";

/// So many corrections are shown before the library is resolved. The next one waits for
/// that, or somebody who never stops would keep it from ending.
pub(super) const MOST: usize = 100;

/// The catalog revision that waits to be resolved, where all that it changed is shown.
pub(crate) fn unresolved_titles(connection: &Connection) -> Result<Option<i64>, Error> {
    let waiting = connection.prepare_cached(
        "SELECT m.catalog_revision FROM library_meta m
         JOIN library_revision r ON r.rev = m.catalog_revision AND r.method = ?1
         WHERE m.projected_catalog_revision < m.catalog_revision",
    );
    Ok(waiting?.query_row([METHOD], |r| r.get(0)).optional()?)
}

/// Whether all that was changed in the library is shown, also where it is still to be
/// resolved after titles.
pub fn is_all_shown(connection: &Connection) -> Result<bool, Error> {
    let now = watermarks(connection)?;
    let is_projected = now.projected_catalog_rev >= now.catalog_rev;
    Ok(is_projected || unresolved_titles(connection)?.is_some())
}

/// The row of a song or a track and its title, by the correction that was the last write to
/// the catalog, or else by its files. `None` where that is for the resolver to say: more
/// than titles was to be resolved before, the row leads to another or another to it, or
/// no file of it is there.
fn title_now(
    connection: &Connection,
    catalog: i64,
    (kind, entity): (Kind, Id),
) -> Result<Option<(i64, Option<String>)>, Error> {
    let of = match kind {
        Kind::Recording => "recording_id",
        Kind::TrackAppearance => "track_id",
        _ => return Ok(None),
    };
    let row = entity_id_by_public(connection, kind, entity)?;
    let is_known = connection
        .prepare_cached(
            "SELECT 1 FROM library_meta m
             JOIN library_revision was ON was.rev = ?1 - 1
             JOIN library_revision changed ON changed.rev = was.catalog_revision
             WHERE m.catalog_revision = ?1
               AND (changed.rev = m.projected_catalog_revision OR changed.method = ?2)
               AND NOT EXISTS (SELECT 1 FROM entity_successor
                               WHERE entity_id = ?3 OR successor_id = ?3)",
        )?
        .exists((catalog, METHOD, row))?;
    if !is_known {
        return Ok(None);
    }
    let files: BTreeSet<i64> = connection
        .prepare_cached(&format!(
            "SELECT source_item_id FROM placement WHERE {of} = ?1"
        ))?
        .query_map([row], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let library = load_files(connection, &files)?;
    let is_there = |item: &&Item| !item.retired && item.audio.is_some();
    let files = library.items.iter().filter(is_there);
    if files.clone().next().is_none() {
        return Ok(None);
    }
    let is_of_it =
        |of: &&MetadataEdit| of.kind == kind && of.entity.raw() == row && of.field == TITLE;
    let edit = library.edits.iter().rfind(is_of_it);
    let title = edit.map(|edit| edit.value.clone());
    Ok(Some((row, title.or_else(|| title_of(files)))))
}

impl Catalog {
    /// Shows the title that this write corrected, and has the library resolved after it.
    /// `None` where the title is shown only by that.
    pub(crate) fn show_title(
        &self,
        written: &Written,
        of: (Kind, Id),
    ) -> Result<Option<ProjectedWrite>, Error> {
        if written.replayed || !self.resolver.count_title()? {
            return Ok(None);
        }
        let (kind, catalog) = (of.0, written.catalog_revision);
        let Some((row, title)) = self.read_snapshot(|c| title_now(c, catalog, of))? else {
            return Ok(None);
        };
        let request = WriteRequest {
            method: METHOD,
            command: None,
            client: None,
        };
        let commit =
            self.commit_catalog_projection(request, catalog, Vec::new(), None, move |conn, _| {
                let written = title.as_deref().unwrap_or_default();
                if kind == Kind::Recording {
                    conn.execute(
                        "UPDATE recording SET display_title = ?2, rev = ?3 WHERE id = ?1",
                        (row, &title, conn.rev()),
                    )?;
                } else {
                    conn.execute(
                        "UPDATE track SET display_title = ?2, filed_title = ?3, rev = ?4
                         WHERE id = ?1",
                        (row, &title, filed_text(written, None), conn.rev()),
                    )?;
                    conn.execute(
                        "UPDATE search_text SET title = ?2 WHERE rowid = ?1",
                        (row, fold(written)),
                    )?;
                }
                let delta = CatalogDurableDelta {
                    touched: InvalidationSet::METADATA,
                    is_unresolved: true,
                    ..CatalogDurableDelta::default()
                };
                Ok(((), delta))
            });
        let commit = match commit {
            // Something else changed the catalog since, and all of it is resolved.
            Err(Error::PlanStale) => return Ok(None),
            commit => commit?,
        };
        self.resolver
            .follow_titles(commit.written.catalog_revision)?;
        Ok(Some(ProjectedWrite {
            written: written.clone(),
            projected: true,
            projected_catalog_revision: commit.projected_catalog_revision,
        }))
    }
}

/// The titles of songs and of tracks written since this revision, by their rows.
pub(super) type Titles = [Vec<(i64, Option<String>)>; 2];

pub(super) fn titles_since(connection: &Connection, rev: i64) -> Result<Titles, Error> {
    let of = |table: &str| -> Result<_, Error> {
        let sql = format!("SELECT id, display_title FROM {table} WHERE rev > ?1");
        let mut titles = connection.prepare_cached(&sql)?;
        let titles = titles.query_map([rev], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(titles.collect::<Result<_, _>>()?)
    };
    Ok([of("recording")?, of("track")?])
}

impl Shown {
    pub(super) fn take_titles(&mut self, [songs, tracks]: Titles) {
        self.ahead.extend(songs.iter().chain(&tracks).cloned());
        for (row, title) in songs {
            if let Some(shown) = self.recordings.get_mut(&RecordingKey::from_raw(row)) {
                shown.0 = title;
            }
        }
        for (row, title) in tracks {
            let track = TrackKey::from_raw(row);
            if let Some(shown) = self.search.get_mut(&track) {
                shown.0 = fold(title.as_deref().unwrap_or_default());
            }
            if let Some(shown) = self.appearances.get_mut(&track) {
                shown.0 = title;
            }
        }
    }

    /// Tells where the resolver finds another title than was shown ahead of it, though
    /// nothing but titles changed. It puts that right, and nobody would hear of the fault.
    /// It knows of no title that was shown before the catalog was read into memory.
    pub(super) fn check_titles(&self, found: &Resolution) {
        let songs = found.recordings.iter().filter(|of| of.projected);
        let songs = songs.filter_map(|of| Some((of.r.row()?.raw(), &of.title)));
        let tracks = found.appearances.iter();
        let tracks = tracks.filter_map(|of| Some((of.r.row()?.raw(), &of.title)));
        for (row, title) in songs.chain(tracks) {
            if self.ahead.get(&row).is_some_and(|shown| shown != title) {
                tracing::warn!(row, "a title was shown that the resolver does not find");
                debug_assert!(false, "row {row} was shown with another title");
            }
        }
    }
}
