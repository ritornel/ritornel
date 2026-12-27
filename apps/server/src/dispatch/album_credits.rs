//! `albums.credits`: who made an album, from what is stored, and how far the
//! services are that are asked. It waits for none of them. See "Reading them"
//! in docs/internals/album-credits.md.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use ritornel_contract::{
    AlbumCredits, AlbumGetParams, CreditPage, CreditProvider, Event, LibraryChange, LibraryEvent,
    RpcError,
};
use ritornel_engine::artist_links::may_have_portrait;
use ritornel_engine::credit_page::{Counted, Words, fill, links_in, people_on};
use ritornel_engine::credit_sources::{Matched, external};
use ritornel_engine::identification::Identifier;
use ritornel_source::ExternalId;

use super::pages::not_found;
use super::playback::refused;
use super::{Core, Stores};
use crate::artwork::look_for_people;
use crate::crediting::Glance;

/// What is known of a service without asking it.
pub(crate) struct Known {
    pub(crate) key: &'static str,
    name: &'static str,
    /// The address of its page about a release of its own.
    page: fn(&ExternalId) -> Option<String>,
    /// Whether an ID is of a release of its own.
    takes: fn(&ExternalId) -> bool,
}

/// The services, in the order they are asked: the one of recordings, and then
/// those of editions. A build without them asks nobody, and names nobody.
#[cfg(feature = "musicbrainz")]
pub(crate) const SERVICES: &[Known] = &[
    Known {
        key: ritornel_musicbrainz::KEY,
        name: ritornel_musicbrainz::NAME,
        page: ritornel_musicbrainz::page,
        takes: ritornel_musicbrainz::takes,
    },
    #[cfg(feature = "discogs")]
    Known {
        key: ritornel_discogs::KEY,
        name: ritornel_discogs::NAME,
        page: ritornel_discogs::page,
        takes: ritornel_discogs::takes,
    },
];
#[cfg(not(feature = "musicbrainz"))]
pub(crate) const SERVICES: &[Known] = &[];

/// The files that say how the services word their roles.
#[cfg(feature = "musicbrainz")]
const ROLE_WORDS: &[&str] = &[
    ritornel_musicbrainz::ROLE_WORDS,
    #[cfg(feature = "discogs")]
    ritornel_discogs::ROLE_WORDS,
];
#[cfg(not(feature = "musicbrainz"))]
const ROLE_WORDS: &[&str] = &[];

/// Read once. A test reads the files, so none that is shipped is refused.
fn words() -> &'static Words {
    static WORDS: OnceLock<Words> = OnceLock::new();
    WORDS.get_or_init(|| {
        Words::read(ROLE_WORDS).unwrap_or_else(|error| {
            tracing::error!(%error, "roles are printed as the services have them");
            Words::default()
        })
    })
}

/// The address of the page about a release at its service.
pub(super) fn address(release: &Identifier) -> Option<String> {
    let release = external(release);
    SERVICES.iter().find_map(|known| (known.page)(&release))
}

impl Core {
    /// `albums.credits`: who made one album. What is left to ask about it goes
    /// before all else, and from then on the people in the answer have portraits looked
    /// for.
    pub(super) fn album_credits(
        &self,
        stores: &Stores,
        params: &AlbumGetParams,
    ) -> Result<AlbumCredits, RpcError> {
        let sources: Vec<&str> = SERVICES.iter().map(|known| known.key).collect();
        let lookups = self.services.online.is_some();
        // By the service, and not by whether this run may ask it.
        let takes = |source: &str, link: &Identifier| {
            let mut known = SERVICES.iter().filter(|known| known.key == source);
            known.any(|known| (known.takes)(&external(link)))
        };
        let read = self.library(stores, |library| {
            let read = library.credits_snapshot(|at| {
                let Some(mut evidence) = at.evidence(params.album, lookups, &sources, links_in)?
                else {
                    return Ok(None);
                };
                let Some(matched) = evidence.matched.take() else {
                    return Ok(Some((evidence, None)));
                };
                let counted = Counted::of(&matched, self.services.policy.as_deref(), takes);
                let titles = evidence.tracks.iter();
                let titles: Vec<&str> = titles
                    .map(|(_, title)| title.as_deref().unwrap_or_default())
                    .collect();
                let page = counted.page(&titles, words());
                // Every page counts until it is known which entries fit.
                let portraits = at.portraits(&people_on(&page), may_have_portrait)?;
                Ok(Some((evidence, Some((matched, counted, page, portraits)))))
            });
            read.map_err(refused)?.ok_or_else(|| not_found("album"))
        })?;
        let (evidence, of_match) = read;
        let mut answer = AlbumCredits {
            release_id: evidence.release.into(),
            identification: evidence.identification,
            providers: Vec::new(),
            track_ids: Vec::new(),
            sections: Vec::new(),
            more_entries: 0,
            portrait_sources: Vec::new(),
            library_revision: evidence.library_revision,
        };
        let Some((matched, counted, page, portraits)) = of_match else {
            return Ok(answer);
        };
        answer.providers = self.providers(&matched.album, &counted);
        let tracks = evidence.tracks.iter().map(|(id, _)| (*id).into());
        let filled = fill(&mut answer, tracks.collect(), page, &portraits).map_err(refused)?;
        self.library(stores, |library| {
            look_for_people(self, library, filled.without_portrait).map_err(refused)
        })?;
        let from: BTreeSet<String> = filled.from.iter().filter_map(address).collect();
        for provider in &mut answer.providers {
            provider.pages.retain(|page| from.contains(&page.url));
        }
        Ok(answer)
    }

    /// The services, for an album that is matched, with the page of each release
    /// that was read.
    fn providers(&self, album: &Matched, counted: &Counted) -> Vec<CreditProvider> {
        let editions = SERVICES.get(1..).unwrap_or_default().iter();
        let editions: Vec<&str> = editions.map(|known| known.key).collect();
        let progress =
            Glance::new(self, &counted.stored).progress_of(&editions, album, &counted.links());
        crate::crediting::are_damaged(self, counted.damaged.clone());
        crate::crediting::are_refuted(self, counted.stored.refuted.clone());
        if progress.is_due() {
            self.crediting().look_at(album.to.clone());
        }
        let read: Vec<Identifier> = counted.releases().collect();
        let known = SERVICES.iter().zip(progress.states());
        let providers = known.map(|(known, state)| {
            let own = read.iter().filter_map(|id| (known.page)(&external(id)));
            CreditProvider {
                key: known.key.to_owned(),
                name: known.name.to_owned(),
                state,
                pages: own.map(|url| CreditPage { url }).collect(),
            }
        });
        providers.collect()
    }

    /// Tells every subscribed session that credits changed. In the server covers go
    /// by them, as a release's barcode and the pictures of a linked one do.
    pub(crate) fn credits_changed(&self, library: u64, catalog: u64) {
        self.artwork().wake();
        self.publish(&Event::Library(LibraryEvent {
            library_revision: library,
            catalog_revision: catalog,
            changed: vec![LibraryChange::Credits],
        }));
    }
}
