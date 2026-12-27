//! The files, rip logs and CUE sheets that one release is identified by, read
//! without the rest of the library. What they say is told as it is for all of
//! them, so what is read here is all that this may turn on: which disc a file is
//! on can depend on files of other releases. See "Reading one release" in
//! docs/internals/identification.md.

use std::collections::BTreeSet;
use std::sync::Arc;

use ritornel_domain::library::Library;
use ritornel_domain::{EXTRACTOR_VERSION, disc_in_title, disc_of_folder};
use rusqlite::Connection;

use crate::Error;
use crate::curation_store::corrected_files;
use crate::match_row::{parent, within};
use crate::resolver_task::{InRamDisc, load_files, read_discs_of};
use crate::walk::folder_of;

/// A folder, by its source and its path there.
type Folder = (i64, String);

/// Files, or sidecars, by their rows.
type Rows = BTreeSet<i64>;

/// The library as far as it says what these files are, and the layouts of their
/// discs.
pub(crate) fn library_of(
    connection: &Connection,
    files: &Rows,
) -> Result<(Library, Arc<Vec<InRamDisc>>), Error> {
    if files.is_empty() {
        return Ok(Default::default());
    }
    let folders = folders_of(connection, files)?;
    let mut tagged = Rows::new();
    for folder in &folders {
        tagged.extend(files_in(connection, folder)?);
        // Folders of one album are told to be its discs only where the name of
        // each says which.
        let name = folder.1.rsplit('/').next();
        if name.and_then(disc_of_folder).is_some() {
            tagged.extend(files_beside(connection, folder)?);
        }
    }
    let mut library = load_files(connection, &tagged)?;
    let others = files_titled_alike(connection, &library)?;
    if !others.is_subset(&tagged) {
        tagged.extend(others);
        library = load_files(connection, &tagged)?;
    }
    Ok((library, discs_in(connection, &folders)?))
}

/// The folders that these files are in.
fn folders_of(connection: &Connection, files: &Rows) -> Result<BTreeSet<Folder>, Error> {
    let mut statement = connection
        .prepare_cached("SELECT source_id, provider_key FROM source_item WHERE id = ?1")?;
    let mut folders = BTreeSet::new();
    for file in files {
        folders.insert(statement.query_row([file], |row| {
            let path: String = row.get("provider_key")?;
            Ok((row.get("source_id")?, folder_of(&path).to_owned()))
        })?);
    }
    Ok(folders)
}

/// The files right in a folder, those that are missing among them.
fn files_in(connection: &Connection, (source, folder): &Folder) -> Result<Rows, Error> {
    let (from, to) = within(folder);
    let mut statement = connection.prepare_cached(
        "SELECT id FROM source_item
         WHERE source_id = ?1 AND item_kind = 'file' AND retired_at_ms IS NULL
           AND provider_key >= ?2 AND provider_key < ?3
           AND instr(substr(provider_key, length(?2) + 1), '/') = 0",
    )?;
    let files = statement.query_map((source, from, to), |row| row.get("id"))?;
    Ok(files.collect::<Result<_, _>>()?)
}

/// The files of a folder and of all that are in the same one, but for those of the
/// folders inside them.
fn files_beside(connection: &Connection, (source, folder): &Folder) -> Result<Rows, Error> {
    let (from, to) = within(folder_of(folder));
    let mut statement = connection.prepare_cached(
        "SELECT id, provider_key FROM source_item
         WHERE source_id = ?1 AND item_kind = 'file' AND retired_at_ms IS NULL
           AND provider_key >= ?2 AND provider_key < ?3",
    )?;
    let mut files = statement.query((source, from, to))?;
    let mut beside = Rows::new();
    while let Some(row) = files.next()? {
        let path: String = row.get("provider_key")?;
        if folder_of(folder_of(&path)) == folder_of(folder) {
            beside.insert(row.get("id")?);
        }
    }
    Ok(beside)
}

/// The files of the whole library that may have the title of an album among these
/// where that title says which disc it is. One of them with a tag for another disc
/// says that the title is no disc's. It looks through the tags as they are stored,
/// and at more files than have the title, but at none where no title says so.
fn files_titled_alike(connection: &Connection, library: &Library) -> Result<Rows, Error> {
    let titles = library
        .items
        .iter()
        .filter_map(|of| of.facts.album.as_ref());
    let titles: BTreeSet<&String> = titles
        .filter(|title| disc_in_title(title).is_some())
        .collect();
    if titles.is_empty() {
        return Ok(Rows::new());
    }
    // As a tag is stored, without the quotes.
    let stored = titles.into_iter().map(|title| {
        let quoted = serde_json::to_string(title)?;
        let text = quoted.strip_prefix('"').and_then(|of| of.strip_suffix('"'));
        Ok(text.unwrap_or(&quoted).to_owned())
    });
    let stored: Vec<String> = stored.collect::<Result<_, Error>>()?;
    let mut statement = connection.prepare_cached(
        "SELECT si.id FROM source_item si
         LEFT JOIN source_item_facts f ON f.revision_id = si.current_revision_id
         WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
           AND (f.extractor_version IS NOT ?1
                OR EXISTS (SELECT 1 FROM json_each(?2) WHERE instr(f.claims_json, value) > 0))",
    )?;
    let params = (EXTRACTOR_VERSION, serde_json::to_string(&stored)?);
    let files = statement.query_map(params, |row| row.get("id"))?;
    let mut files: Rows = files.collect::<Result<_, _>>()?;
    // A listener may have given a file the title.
    files.extend(corrected_files(connection)?.into_keys());
    Ok(files)
}

/// The layouts of the discs in these folders. The sidecars in a folder count,
/// those in the ones inside it, and those in the one that it is in, by whether
/// there are files of music with them.
fn discs_in(
    connection: &Connection,
    folders: &BTreeSet<Folder>,
) -> Result<Arc<Vec<InRamDisc>>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT id, rel_path FROM sidecar
         WHERE source_id = ?1 AND current = 1 AND missing_since_ms IS NULL
           AND rel_path >= ?2 AND rel_path < ?3
           AND (NOT ?4 OR instr(substr(rel_path, length(?2) + 1), '/') = 0)",
    )?;
    let mut sidecars = Rows::new();
    let mut around = folders.clone();
    for (source, folder) in folders {
        let above = parent(folder);
        for (place, is_above) in [(Some(&**folder), false), (above, true)] {
            let Some(place) = place else { continue };
            let (from, to) = within(place);
            let mut found = statement.query((source, from, to, is_above))?;
            while let Some(row) = found.next()? {
                let path: String = row.get("rel_path")?;
                let of = folder_of(&path);
                if of == place || parent(of) == Some(place) {
                    sidecars.insert(row.get("id")?);
                    around.insert((*source, of.to_owned()));
                }
            }
        }
    }
    if sidecars.is_empty() {
        return Ok(Arc::default());
    }
    let mut files = Rows::new();
    for folder in &around {
        files.extend(files_in(connection, folder)?);
    }
    read_discs_of(connection, &files, &sidecars)
}
