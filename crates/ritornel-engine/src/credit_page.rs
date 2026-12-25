//! The page of an album's credits, from what is stored of it: worked out each
//! time that it is read, from the titles that the album's tracks have now.
//! See "Reading them" in docs/internals/album-credits.md.

use std::collections::{BTreeMap, BTreeSet};

pub use ritornel_catalog::credit_store::{CreditEvidence, MatchEvidence};
use ritornel_contract::{
    AlbumCredits, CreditEntry, CreditHeading, CreditRole, CreditSection, MAX_CREDITS_BYTES,
    MAX_ENTRY_ROLES, TrackId, TrackSpan,
};
pub use ritornel_domain::credits::Words;
use ritornel_domain::credits::{Entry, EntryRole, Heading, Page, Release, Section, arrange, merge};
use ritornel_domain::identify::{Identifier, Policy, shortened};
use ritornel_source::ReleaseCredits;
use serde::Serialize;

use crate::album_credits::{identifier, release};
use crate::credit_sources::{
    Document, Linked, MOST_EDITIONS, Matched, Said, Stored, Subject, credits_in,
};

/// What counts in an album's credits, as the services said it.
#[derive(Debug, Default)]
pub struct Counted {
    /// The release that it is matched to.
    pub release: Option<ReleaseCredits>,
    /// Its editions, each once, by the ID that its source has it by now.
    pub editions: Vec<ReleaseCredits>,
    /// What is known of all that is stored of it.
    pub stored: Stored,
    /// What is damaged.
    pub damaged: Vec<Subject>,
}

fn subject(source: &str, id: &Identifier) -> Subject {
    Subject {
        source: source.to_owned(),
        id: id.clone(),
    }
}

/// What the release of this document links to: its editions elsewhere, and
/// their albums.
pub fn links_in(document: &Document) -> Vec<Identifier> {
    links(credits_in(document).as_ref())
}

fn links(release: Option<&ReleaseCredits>) -> Vec<Identifier> {
    let links = release.into_iter().flat_map(|of| &of.links);
    links.map(identifier).collect()
}

impl Counted {
    /// What the release that it is matched to links to.
    pub fn links(&self) -> Vec<Identifier> {
        links(self.release.as_ref())
    }

    /// Reads what is stored. The editions are those of the choices that are
    /// usable. `policy` tells whether one that the release links to is the same
    /// album, as it does when it is chosen. Without one nothing is tested.
    /// `takes` tells whether a source is asked about a link as a release.
    pub fn of(
        evidence: &MatchEvidence,
        policy: Option<&Policy>,
        takes: impl Fn(&str, &Identifier) -> bool,
    ) -> Self {
        let album = &evidence.album;
        let mut counted = Self::default();
        let mut read = BTreeMap::new();
        for (of, (document, asked)) in &evidence.documents {
            let credits = credits_in(document);
            if credits.is_none() && matches!(document.said, Said::Found(_)) {
                counted.damaged.push(of.clone());
                continue;
            }
            counted.stored.asked.insert(of.clone(), *asked);
            read.extend(credits.map(|credits| (of, credits)));
        }
        // One source is asked about it.
        let of_release = read.keys().copied().find(|of| of.id == album.to);
        counted.release = of_release.and_then(|of| read.remove(of));
        let mut known = BTreeSet::new();
        for source in album.choices.keys() {
            let links = counted.links().into_iter();
            let links: Vec<_> = links.filter(|link| takes(source, link)).collect();
            if policy.is_some_and(|of| counted.is_refuted(album, source, &links, &read, of)) {
                let of = (album.to.clone(), source.clone());
                counted.stored.refuted.insert(of);
            }
            let choice = counted.stored.usable(album, source);
            for id in choice.into_iter().flat_map(|choice| &choice.documents) {
                let edition = read.remove(&subject(source, id));
                let edition = edition.filter(|of| known.insert(of.edition.clone()));
                counted.editions.extend(edition);
            }
        }
        counted
    }

    /// Whether what is stored now speaks against the choice of a source: an
    /// edition is another album, or a link that decided on it is damaged.
    fn is_refuted(
        &self,
        album: &Matched,
        source: &str,
        links: &[Identifier],
        read: &BTreeMap<&Subject, ReleaseCredits>,
        policy: &Policy,
    ) -> bool {
        let mut linked = Linked::default();
        let stored = links.iter().map(|link| subject(source, link));
        let stored = stored.filter(|of| self.stored.asked.contains_key(of) || self.is_damaged(of));
        for of in stored.take(MOST_EDITIONS) {
            if self.is_damaged(&of) {
                return true;
            }
            if let (Some(release), Some(there)) = (&self.release, read.get(&of))
                && linked.test(release, of.id, there.clone(), policy).is_ok()
            {
                break;
            }
        }
        let chosen = album.choices.get(source).into_iter();
        let mut chosen = chosen.flat_map(|choice| &choice.documents);
        chosen.any(|id| linked.rejects(id, read.get(&subject(source, id))))
    }

    fn is_damaged(&self, of: &Subject) -> bool {
        self.damaged.contains(of)
    }

    /// The releases that were read.
    pub fn releases(&self) -> impl Iterator<Item = Identifier> {
        let all = self.release.iter().chain(&self.editions);
        all.map(|of| identifier(&of.edition))
    }

    /// The page for tracks with these titles. For an album without editions the
    /// release that it is matched to stands alone.
    pub fn page(&self, titles: &[&str], words: &Words) -> Page {
        let recordings = self.release.as_ref().map(release);
        let recordings = recordings.as_ref();
        let editions: Vec<Release> = self.editions.iter().map(release).collect();
        let credits = merge(titles, &editions, recordings);
        arrange(&credits, titles, &editions, recordings, words)
    }
}

/// Puts a page into the answer, which has neither tracks nor sections yet, as
/// far as it fits. Gives the releases that the entries in it are from.
pub fn fill(
    answer: &mut AlbumCredits,
    tracks: Vec<TrackId>,
    page: Page,
) -> Result<BTreeSet<Identifier>, crate::Error> {
    fill_to(answer, tracks, page, MAX_CREDITS_BYTES)
}

fn fill_to(
    answer: &mut AlbumCredits,
    tracks: Vec<TrackId>,
    page: Page,
    most: usize,
) -> Result<BTreeSet<Identifier>, crate::Error> {
    let mut from = BTreeSet::new();
    let first = page.first.into_iter().map(|section| (section, false));
    let secondary = page.later.into_iter().map(|section| (section, true));
    let sections: Vec<_> = first.chain(secondary).collect();
    let all: usize = sections.iter().map(|(of, _)| of.entries.len()).sum();
    // What the entries are about has to fit first. The count may have more
    // digits than now.
    let with_tracks = bytes(answer)? + bytes(&tracks)? + 10;
    let Some(mut left) = most.checked_sub(with_tracks) else {
        answer.more_entries = count(all);
        return Ok(from);
    };
    let mut listed = 0;
    for (Section { heading, entries }, secondary) in sections {
        let mut section = CreditSection {
            heading: heading_of(heading),
            secondary,
            entries: Vec::new(),
        };
        let mut heading = bytes(&section)? + 1;
        for of in entries {
            let releases = of.releases.clone();
            let entry = entry(of);
            let more = std::mem::take(&mut heading) + bytes(&entry)? + 1;
            // No smaller one after the first that is too much takes its place.
            left = left.saturating_sub(more);
            if left == 0 {
                break;
            }
            section.entries.push(entry);
            from.extend(releases);
        }
        listed += section.entries.len();
        if !section.entries.is_empty() {
            answer.sections.push(section);
        }
        if left == 0 {
            break;
        }
    }
    answer.more_entries = count(all - listed);
    if listed > 0 {
        answer.track_ids = tracks;
    }
    Ok(from)
}

/// How many bytes this takes on the wire.
fn bytes(of: &impl Serialize) -> Result<usize, crate::Error> {
    Ok(serde_json::to_vec(of)?.len())
}

fn entry(of: Entry) -> CreditEntry {
    let more_roles = of.roles.len().saturating_sub(MAX_ENTRY_ROLES);
    CreditEntry {
        name: shortened(of.name),
        tracks: spans(&of.tracks),
        roles: of
            .roles
            .into_iter()
            .take(MAX_ENTRY_ROLES)
            .map(role)
            .collect(),
        more_roles: count(more_roles),
    }
}

fn role(of: EntryRole) -> CreditRole {
    CreditRole {
        text: shortened(of.text),
        tracks: spans(&of.tracks),
        implied: of.implied,
    }
}

fn heading_of(heading: Heading) -> CreditHeading {
    match heading {
        Heading::Performers => CreditHeading::Performers,
        Heading::Writing => CreditHeading::Writing,
        Heading::ProductionAndSound => CreditHeading::ProductionAndSound,
        Heading::Assistants => CreditHeading::Assistants,
        Heading::Artwork => CreditHeading::Artwork,
        Heading::Business => CreditHeading::Business,
    }
}

/// These places, with those next to one another together.
fn spans(tracks: &BTreeSet<usize>) -> Vec<TrackSpan> {
    let mut spans: Vec<TrackSpan> = Vec::new();
    for track in tracks.iter().copied().map(count) {
        match spans.last_mut() {
            Some(span) if span.last.checked_add(1) == Some(track) => span.last = track,
            _ => spans.push(TrackSpan {
                first: track,
                last: track,
            }),
        }
    }
    spans
}

fn count(many: usize) -> u32 {
    u32::try_from(many).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use ritornel_domain::credits::Key;

    use super::*;
    use crate::Id;

    /// Somebody by number, with this many roles.
    fn person(number: usize, name: &str, roles: usize) -> Entry {
        let tracks = BTreeSet::from([0, 1, 2, 5, 7, 8]);
        Entry {
            keys: vec![Key::Name(number.to_string())],
            name: name.to_owned(),
            roles: (0..roles)
                .map(|role| EntryRole {
                    text: format!("Role {role}"),
                    tracks: tracks.clone(),
                    basis: BTreeSet::new(),
                    implied: role == 1,
                })
                .collect(),
            tracks,
            same_name: false,
            placeholder: false,
            releases: BTreeSet::from([release_of(number)]),
        }
    }

    fn release_of(number: usize) -> Identifier {
        Identifier {
            scheme: "tin:release".to_owned(),
            value: number.to_string(),
        }
    }

    fn page(performers: Vec<Entry>, artwork: Vec<Entry>) -> Page {
        let section = |heading, entries| Section { heading, entries };
        Page {
            tracks: 9,
            first: vec![section(Heading::Performers, performers)],
            later: vec![section(Heading::Artwork, artwork)],
        }
    }

    fn track_ids(many: usize) -> Vec<TrackId> {
        (0..many)
            .map(|at| Id::from_bytes((at as u128).to_be_bytes()).into())
            .collect()
    }

    /// The answer for an album of this many tracks, in this many bytes.
    fn filled(page: Page, tracks: usize, most: usize) -> AlbumCredits {
        filled_from(page, tracks, most).0
    }

    /// It, and how many releases it is from.
    fn filled_from(page: Page, tracks: usize, most: usize) -> (AlbumCredits, usize) {
        let release = "release_00000000000070008000000000000001";
        let answer = serde_json::json!({
            "releaseId": release, "providers": [], "trackIds": [], "sections": [],
            "moreEntries": 0, "libraryRevision": 5,
            "identification": {"releaseId": release, "seen": "s", "outcome": "nothing",
                "tied": [], "decidedAtMs": 1, "dormantChoices": [],
                "moreDormantChoices": 0, "refusals": [], "moreRefusals": 0},
        });
        let mut answer: AlbumCredits = serde_json::from_value(answer).unwrap();
        let from = fill_to(&mut answer, track_ids(tracks), page, most).unwrap();
        assert!(bytes(&answer).unwrap() <= most);
        (answer, from.len())
    }

    /// How many entries each section has, and how many more there are.
    fn listed(answer: &AlbumCredits) -> (Vec<usize>, u32) {
        let sections = answer.sections.iter().map(|of| of.entries.len());
        (sections.collect(), answer.more_entries)
    }

    #[test]
    fn entry_has_its_tracks_in_spans() {
        let one = |number| vec![person(number, "Ada Quill", 1)];
        let answer = filled(page(one(1), one(2)), 9, MAX_CREDITS_BYTES);
        let [performers, artwork] = &answer.sections[..] else {
            panic!("{answer:?}");
        };
        assert_eq!((performers.secondary, artwork.secondary), (false, true));
        assert_eq!((answer.track_ids.len(), answer.more_entries), (9, 0));
        let entry = serde_json::to_value(&performers.entries[0]).unwrap();
        let tracks = serde_json::json!([
            {"first": 0, "last": 2}, {"first": 5, "last": 5}, {"first": 7, "last": 8},
        ]);
        let expected = serde_json::json!({
            "name": "Ada Quill", "tracks": tracks,
            "roles": [{"text": "Role 0", "tracks": tracks, "implied": false}],
            "moreRoles": 0,
        });
        assert_eq!(entry, expected);
    }

    #[test]
    fn names_and_roles_have_a_limit() {
        let mut long = person(1, &"N".repeat(300), 55);
        long.roles[0].text = "R".repeat(300);
        long.roles[1].text = "R".repeat(200);
        let answer = filled(page(vec![long], Vec::new()), 9, MAX_CREDITS_BYTES);
        let entry = &answer.sections[0].entries[0];
        assert_eq!((entry.roles.len(), entry.more_roles), (50, 5));
        for cut in [&entry.name, &entry.roles[0].text] {
            assert_eq!(cut.chars().count(), 200);
            assert!(cut.ends_with('\u{2026}'), "{cut}");
        }
        assert_eq!(entry.roles[1].text, "R".repeat(200));
        assert!(!entry.roles[0].implied && entry.roles[1].implied);
    }

    /// The last ones are left out, and none after the first that is too much
    /// is listed. No heading stands over nobody.
    #[test]
    fn answer_has_a_limit() {
        let people = |many: usize| -> Vec<Entry> {
            (0..many)
                .map(|number| person(number, "Ada Quill", 1))
                .collect()
        };
        let whole = || page(people(5), people(3));
        let size = |tracks| bytes(&filled(whole(), tracks, usize::MAX)).unwrap();
        // A few bytes are kept back, for commas and the digits of the count.
        assert_eq!(listed(&filled(whole(), 9, size(9) + 20)), (vec![5, 3], 0));
        let mut cuts = BTreeSet::new();
        for most in (500..size(9)).step_by(7) {
            let (answer, from) = filled_from(whole(), 9, most);
            let (sections, more) = listed(&answer);
            // Each of the five performers is of a release, and so are the artists.
            assert_eq!(from, sections.first().copied().unwrap_or_default());
            let all = sections.iter().sum::<usize>() + more as usize;
            assert_eq!((all, sections.contains(&0)), (8, false), "{most}");
            assert_eq!(answer.track_ids.is_empty(), sections.is_empty(), "{most}");
            cuts.insert(more);
        }
        assert_eq!(cuts, (1..=8).collect());

        let mut second = people(5);
        second[1].name = "N".repeat(150);
        // There is room for the third, and not for the second.
        let one = bytes(&filled(page(people(1), Vec::new()), 9, usize::MAX)).unwrap();
        let answer = filled(page(second, people(3)), 9, one + 250);
        assert_eq!(listed(&answer), (vec![1], 7));

        // The tracks alone are too much for any entry.
        let answer = filled(whole(), 20_000, MAX_CREDITS_BYTES);
        assert_eq!(listed(&answer), (Vec::new(), 8));
        assert_eq!(answer.track_ids, []);
    }
}
