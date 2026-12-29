//! `albums.credits`: who made an album, from what is stored, and how far the
//! services are that are asked. It waits for none of them. See "Reading them"
//! in docs/internals/album-credits.md.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use ritornel_contract::{
    AlbumCredits, AlbumDetails, AlbumGetParams, AlbumRef, CreditPage, CreditProvider, Event,
    IdentificationOutcome, LibraryChange, LibraryEvent, RpcError, TrackId,
};
use ritornel_engine::artist_links::{lineup_of, may_have_portrait, verified_in};
use ritornel_engine::artwork::PersonId;
use ritornel_engine::credit_page::{
    BandLineup, Counted, CreditEvidence, MatchEvidence, Page, PersonPortraits, Words, fill,
    links_in,
};
use ritornel_engine::credit_sources::{Matched, external};
use ritornel_engine::identification::Identifier;
use ritornel_engine::{Error, LibraryStore};

use super::artwork::clean_credit;
use super::pages::not_found;
use super::playback::refused;
use super::{Core, Stores};
use crate::crediting::Glance;
use crate::identifying::settle;
use crate::providers::CREDIT_SOURCES;
use crate::reconciler::Stage;

/// The contract that has the album's own people apart, as `lead`. A client of an earlier one
/// would not know that they are missing, so it is given them under the headings.
pub(super) const LEAD_SINCE: u32 = 28;

/// Read once. A test reads the files, so none that is shipped is refused.
fn words() -> &'static Words {
    static WORDS: OnceLock<Words> = OnceLock::new();
    WORDS.get_or_init(|| {
        let files: Vec<_> = CREDIT_SOURCES.iter().map(|source| source.roles).collect();
        Words::read(&files).unwrap_or_else(|error| {
            tracing::error!(%error, "roles are printed as the services have them");
            Words::default()
        })
    })
}

/// The address of the page about a release at its service.
pub(super) fn address(release: &Identifier) -> Option<String> {
    let release = external(release);
    CREDIT_SOURCES
        .iter()
        .find_map(|known| (known.page)(&release))
}

/// The credits of an album that is matched, as one read of the library found them.
struct Read {
    matched: MatchEvidence,
    counted: Counted,
    page: Page,
    /// What else is known of the album, with the releases that say it.
    details: Option<(AlbumDetails, BTreeSet<Identifier>)>,
    portraits: PersonPortraits,
}

/// An answer without any credits yet.
fn answer_of(evidence: CreditEvidence) -> (AlbumCredits, Vec<TrackId>) {
    let tracks = evidence.tracks.iter().map(|(id, _)| (*id).into());
    let tracks = tracks.collect();
    let answer = AlbumCredits {
        release_id: evidence.release.into(),
        identification: evidence.identification,
        providers: Vec::new(),
        track_ids: Vec::new(),
        lead: Vec::new(),
        sections: Vec::new(),
        more_entries: 0,
        details: None,
        portrait_sources: Vec::new(),
        library_revision: evidence.library_revision,
    };
    (answer, tracks)
}

impl Core {
    fn read_credits(
        &self,
        library: &LibraryStore,
        album: AlbumRef,
        with_lead: bool,
    ) -> Result<Option<(CreditEvidence, Option<Read>)>, Error> {
        let sources: Vec<&str> = CREDIT_SOURCES.iter().map(|known| known.key).collect();
        let lookups = self.providers().online.is_some();
        // By the service, and not by whether this run may ask it.
        let takes = |source: &str, link: &Identifier| {
            let mut known = CREDIT_SOURCES.iter().filter(|known| known.key == source);
            known.any(|known| (known.takes)(&external(link)))
        };
        library.credits_snapshot(|at| {
            let Some(mut evidence) = at.evidence(album, lookups, &sources, links_in)? else {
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
            let artists: Vec<&str> = counted.artists().into_iter().collect();
            let stored = at.artist_links(&artists)?;
            let merged = counted.merged(&titles, &verified_in(&stored));
            let (signals, mut portraits) =
                merged.signals(at, evidence.release, may_have_portrait)?;
            for (_, of) in portraits.shown.values_mut() {
                clean_credit(&of.source, &mut of.credit);
            }
            let lineup = match with_lead {
                true => {
                    let year = counted.first_year(evidence.first_year);
                    lineup_of(&counted.album_artists(), year, &stored)
                }
                false => BandLineup::default(),
            };
            let page = merged.page(&titles, words(), &lineup, &signals);
            let details = counted.details(&titles);
            // Every page counts until it is known which entries fit.
            let read = Read {
                matched,
                counted,
                page,
                details,
                portraits,
            };
            Ok(Some((evidence, Some(read))))
        })
    }

    /// Whoever `albums.credits` names of an album without a portrait, who may have one,
    /// paired with whether they are an untyped Discogs-only credit appearing solely under
    /// `Artwork` or `Business`.
    pub(crate) fn people_without_portrait(
        &self,
        library: &LibraryStore,
        album: AlbumRef,
    ) -> Result<Vec<(PersonId, bool)>, Error> {
        let Some((evidence, Some(mut read))) = self.read_credits(library, album, true)? else {
            return Ok(Vec::new());
        };
        let (mut answer, tracks) = answer_of(evidence);
        // The owner of a reused portrait handles its refresh. The page keeps
        // showing the previous crop while this person waits for a replacement.
        read.portraits.shown.retain(|person, (id, _)| {
            read.portraits.reused.contains(person) || !self.artwork().old_crop(*id)
        });
        let filled = fill(&mut answer, tracks, read.page, &read.portraits)?;
        Ok(filled
            .without_portrait
            .into_iter()
            .map(|person| {
                let primary_only = filled.primary_face_only.contains(&person);
                (person, primary_only)
            })
            .collect())
    }

    /// `albums.credits`: who made one album, by what is stored. It has nothing asked.
    pub(super) fn album_credits(
        &self,
        stores: &Stores,
        params: &AlbumGetParams,
        with_lead: bool,
    ) -> Result<AlbumCredits, RpcError> {
        let (evidence, read) = self.library(stores, |library| {
            let read = || {
                let read = self.read_credits(library, params.album, with_lead);
                read.map_err(refused)
            };
            let mut found = read()?;
            // It may have been identified and not be stored yet, or be stored since.
            if let Some((evidence, _)) = &found
                && (settle(self, library, evidence.release).map_err(refused)?
                    || evidence.identification.outcome == IdentificationOutcome::Pending)
            {
                found = read()?;
            }
            found.ok_or_else(|| not_found("album"))
        })?;
        let (mut answer, tracks) = answer_of(evidence);
        let Some(read) = read else {
            return Ok(answer);
        };
        answer.providers = self.credit_providers(&read.matched.album, &read.counted);
        let (details, told) = read.details.unzip();
        answer.details = details;
        let filled = fill(&mut answer, tracks, read.page, &read.portraits).map_err(refused)?;
        let from = filled.from.iter().chain(told.iter().flatten());
        let from: BTreeSet<String> = from.filter_map(address).collect();
        for provider in &mut answer.providers {
            provider.pages.retain(|page| from.contains(&page.url));
        }
        Ok(answer)
    }

    /// The services, for an album that is matched, with the page of each release
    /// that was read.
    fn credit_providers(&self, album: &Matched, counted: &Counted) -> Vec<CreditProvider> {
        let editions = CREDIT_SOURCES.get(1..).unwrap_or_default().iter();
        let editions: Vec<&str> = editions.map(|known| known.key).collect();
        let glance = Glance::new(self, &counted.stored, [album]);
        let progress = glance.progress_of(&editions, album, &counted.links());
        drop(glance);
        crate::crediting::are_damaged(self, counted.damaged.clone());
        crate::crediting::are_refuted(self, counted.stored.refuted.clone());
        let read: Vec<Identifier> = counted.releases().collect();
        let known = CREDIT_SOURCES.iter().zip(progress.states());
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
        self.reconciler().wake(Stage::Artwork);
        self.publish(&Event::Library(LibraryEvent {
            library_revision: library,
            catalog_revision: catalog,
            changed: vec![LibraryChange::Credits],
        }));
    }
}
