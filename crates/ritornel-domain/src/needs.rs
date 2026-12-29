//! What is still to be asked of online services. One pure function says it for
//! identification, credits and pictures alike, from what the library holds, the
//! policies and who may be asked. See "What is still needed" in
//! docs/internals/plugins.md.
//!
//! What was asked for and failed is still needed. When it may be asked again is
//! for the caller to keep, by the whole [`Need`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ritornel_contract::Id;
use sha1::{Digest, Sha1};

use crate::artwork::{
    self, Answer, ArtworkPolicy, ArtworkRole, At, KeyKind, NextStep, OwnArt, Picture,
};
use crate::identify::{self, Identifier};

/// What something is asked about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SubjectId {
    /// A release of the library.
    Release(Id),
    /// An artist of the library.
    Artist(Id),
    /// A release at a service that albums of the library are matched to.
    Match(Identifier),
    /// Somebody that an album credits, by their ID at a service.
    Person(String),
    /// A listener's choice of a picture.
    Choice(Id),
}

impl fmt::Display for SubjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Release(id) => write!(f, "release/{id}"),
            Self::Artist(id) => write!(f, "artist/{id}"),
            Self::Match(of) => write!(f, "match/{}/{}", of.scheme, of.value),
            Self::Person(key) => write!(f, "person/{key}"),
            Self::Choice(id) => write!(f, "choice/{id}"),
        }
    }
}

/// What a service is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operation {
    /// Which album a release is.
    Identify,
    /// Who made the release that an album is matched to.
    Credits,
    /// The editions that this release leads to.
    Editions,
    /// What an artist is and links to.
    Links,
    /// The pictures that a source has by a key of this kind.
    Offers(ArtworkRole, KeyKind),
    /// One of those pictures.
    Download(ArtworkRole, KeyKind),
    /// The picture that a listener picked.
    Pick,
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identify => f.write_str("identify"),
            Self::Credits => f.write_str("credits"),
            Self::Editions => f.write_str("editions"),
            Self::Links => f.write_str("links"),
            Self::Offers(role, kind) => write!(f, "offers/{}/{}", role.name(), kind.name()),
            Self::Download(role, kind) => write!(f, "download/{}/{}", role.name(), kind.name()),
            Self::Pick => f.write_str("pick"),
        }
    }
}

/// All that an answer would rest on. An answer to another version of it is no
/// answer, and a failure of another version holds nothing back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct InputVersion([u8; 20]);

impl InputVersion {
    /// That of these parts in this order.
    pub fn of<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut hash = Sha1::new();
        for part in parts {
            // The lengths tell `ab, c` from `a, bc`.
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        Self(hash.finalize().into())
    }

    /// It, to store.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// One thing that a service is still to be asked.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Need {
    /// What it is about.
    pub subject: SubjectId,
    /// The key of who is asked.
    pub provider: String,
    /// What for.
    pub operation: Operation,
    /// What the answer would rest on.
    pub input_version: InputVersion,
}

/// What the library holds, as far as anything is asked for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryFacts {
    /// What each release or artist became that was joined to another.
    pub successors: BTreeMap<Id, Id>,
    /// The releases, to identify.
    pub releases: Vec<ReleaseFacts>,
    /// What albums are matched to, to be credited.
    pub matches: Vec<MatchFacts>,
    /// What pictures are looked for.
    pub pictures: Vec<PictureFacts>,
}

/// A release of the library whose files are all there and that nobody chose the
/// album of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFacts {
    /// It.
    pub id: Id,
    /// A hash of its set of files and all that they say.
    pub evidence: Vec<u8>,
    /// What was decided about it.
    pub decision: Option<DecisionFacts>,
}

/// A stored decision about a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFacts {
    /// The [recorded version](identify::Policy::recorded_version) of its policy.
    pub policy: String,
    /// The version of how replies were read for it.
    pub reader: String,
    /// Whether an album was attached, or a tie found. Neither is looked for again
    /// under a policy that keeps it.
    pub is_settled: bool,
    /// An automatic subset whose omitted media are audio or unknown.
    pub missing_audio: bool,
    /// Whether it was made of the evidence there is now.
    pub is_of_evidence: bool,
    /// Whether the files name what is attached, so that another search would find
    /// no other whatever else they say by now.
    pub is_named: bool,
    /// Whether it lacks what an earlier version did not store.
    pub is_partial: bool,
}

impl DecisionFacts {
    /// Whether this policy would have decided the same. What a policy shipped before
    /// it settled counts as its own. What a listener's own settings decided does not.
    pub fn is_in_force(&self, policy: &identify::Policy) -> bool {
        !(self.is_settled && self.missing_audio)
            && (self.policy == policy.recorded_version()
                || self.is_settled && policy.keeps_matches_of(&self.policy))
    }

    /// Whether it needs no other. `reader` is how replies are read now, where anybody
    /// can be asked.
    pub fn is_answer(&self, policy: &identify::Policy, reader: Option<&str>) -> bool {
        let stands = self.is_of_evidence && self.is_in_force(policy) || self.is_named;
        // The second disc reader adds evidence for the new guards. Older
        // settled matches need no new lookup for those additions alone.
        let compatible = |reader: &str| {
            policy.keeps_matches_of(&self.policy)
                && self
                    .reader
                    .strip_suffix("musicbrainz discs 1")
                    .is_some_and(|prefix| {
                        reader.strip_suffix("musicbrainz discs 2") == Some(prefix)
                    })
        };
        stands && reader.is_none_or(|r| !self.is_partial && (r == self.reader || compatible(r)))
    }
}

/// A release at a service that albums are matched to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchFacts {
    /// It.
    pub to: Identifier,
    /// What each service said about it, by its key.
    pub documents: BTreeMap<String, DocumentFacts>,
    /// The editions that were chosen of each service that has several.
    pub choices: BTreeMap<String, ChoiceFacts>,
}

/// What a service said about a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentFacts {
    /// The version of what asked. That there is no such release is an answer as well.
    pub version: u32,
    /// Whether anything was read of it.
    pub is_found: bool,
    /// The library revision that it was stored at.
    pub rev: i64,
}

/// A choice of editions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceFacts {
    /// What it was made by, which begins with the [`basis`].
    pub basis: String,
    /// Whether every document that it names is there as the reader of now has it.
    pub is_whole: bool,
}

/// What the editions of a match are to be chosen by: the readers of the release that
/// names them and of the editions, and that release as it was stored.
pub fn basis(
    release: (&str, DocumentFacts),
    (editions, version): (&str, u32),
    leads: &str,
) -> String {
    let (
        source,
        DocumentFacts {
            version: of, rev, ..
        },
    ) = release;
    format!("{source} {of}, {editions} {version}, revision {rev}: {leads}")
}

/// An album, an artist or somebody credited that a picture is looked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureFacts {
    /// It.
    pub subject: SubjectId,
    /// What the picture is for.
    pub role: ArtworkRole,
    /// All IDs that it goes by, once what was joined or split is told apart.
    pub ids: BTreeSet<Identifier>,
    /// What it has of its own.
    pub own: OwnArt,
    /// Whether it is an album that is still to be identified. Its names are sent to
    /// nobody before that.
    pub is_unidentified: bool,
    /// Who says what an artist links to, and what was said.
    pub links: LinkFacts,
    /// What it can be looked for by, in any order.
    pub keys: Vec<KeyFacts>,
}

/// What is known of what an artist is and links to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkFacts {
    /// The key of who can say it, if anybody can of this subject.
    pub provider: Option<String>,
    /// When it was said, if it was.
    pub asked_at_ms: Option<i64>,
    /// Whether that named all who are asked by it, so that it stands for good.
    pub is_whole: bool,
    /// Whether they are neither a person nor a group, and so have no portrait.
    pub is_nobody: bool,
    /// Whether they are a group of which it was stored before its members were kept.
    pub lacks_members: bool,
}

impl LinkFacts {
    /// Whether that is to be asked, for the first time or once more.
    pub fn is_due(&self, policy: &ArtworkPolicy, now_ms: i64) -> bool {
        let is_outdated = |at| !self.is_whole && policy.is_outdated(at, now_ms);
        let is_due = self.lacks_members || self.asked_at_ms.is_none_or(is_outdated);
        self.provider.is_some() && is_due
    }
}

/// One way to look for a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFacts {
    /// The key and what is stored by it. A picture that could not be had is
    /// [`NotNow`](Picture::NotNow), so that another may show meanwhile where that is as good.
    pub asked: artwork::Asked,
    /// The value that the source is asked by.
    pub value: String,
    /// What the source calls each picture of its answer.
    pub references: Vec<String>,
}

/// What this source is asked for a picture of a subject that goes by these IDs, and by what.
pub fn picture_need(
    (subject, ids): (SubjectId, &BTreeSet<Identifier>),
    provider: &str,
    operation: Operation,
    by: &[&str],
) -> Need {
    let ids = ids.iter().flat_map(|id| [&*id.scheme, &*id.value]);
    let parts = ids.chain(by.iter().copied()).map(str::as_bytes);
    Need {
        subject,
        provider: provider.to_owned(),
        operation,
        input_version: InputVersion::of(parts),
    }
}

impl PictureFacts {
    /// What is next. There is one need at most, as each goes by the answer to the one before.
    fn need(
        &self,
        policy: &ArtworkPolicy,
        now_ms: i64,
        providers: &[ProviderFacts],
    ) -> Option<Need> {
        if self.is_unidentified {
            return None;
        }
        let need = |provider: &str, operation, by: &[&str]| {
            let of = (self.subject.clone(), &self.ids);
            Some(picture_need(of, provider, operation, by))
        };
        let links = self.links.provider.as_deref().filter(|key| {
            let mut asked = providers.iter();
            asked.any(|of| of.key == *key && of.links) && self.links.is_due(policy, now_ms)
        });
        let learn = || need(links?, Operation::Links, &[]);
        // Who can be asked, and what is a portrait, goes by it.
        if links.is_some() && self.links.asked_at_ms.is_none() {
            return learn();
        }
        if self.links.is_nobody {
            return learn();
        }
        let has_pictures = |key: &str| {
            let mut asked = providers.iter();
            asked.any(|of| of.key == key && of.pictures.contains(&self.role))
        };
        let asked = self.keys.iter().map(|of| match &of.asked {
            asked if has_pictures(&asked.key.source) => asked.clone(),
            asked => artwork::Asked {
                key: asked.key.clone(),
                answer: asked.answer.kept(),
            },
        });
        let mut asked: Vec<_> = asked.collect();
        let mut step = policy.next_step(&asked, self.own, now_ms);
        if step == NextStep::Wait {
            // What is waited for is still needed.
            let answers = asked.iter_mut().filter_map(|of| match &mut of.answer {
                Answer::There(offers) => Some(offers),
                Answer::Unasked | Answer::NotThere { .. } | Answer::NotNow => None,
            });
            for offer in answers.flatten() {
                if offer.picture == Picture::NotNow {
                    offer.picture = Picture::Pending;
                }
            }
            step = policy.next_step(&asked, self.own, now_ms);
        }
        match step {
            NextStep::Ask(at) => {
                let KeyFacts { asked, value, .. } = self.keys.get(at)?;
                let operation = Operation::Offers(self.role, asked.key.kind);
                need(&asked.key.source, operation, &[value])
            }
            NextStep::Download(At { key, offer }) => {
                let of = self.keys.get(key)?;
                let operation = Operation::Download(self.role, of.asked.key.kind);
                let by = [&*of.value, of.references.get(offer)?];
                need(&of.asked.key.source, operation, &by)
            }
            // They may be linked by now to who has a picture of them.
            NextStep::Done(None) => learn(),
            // Their members are asked for once nothing else is wanted of them.
            NextStep::Done(Some(_)) if self.links.lacks_members => learn(),
            NextStep::Done(Some(_)) | NextStep::Wait => None,
        }
    }
}

/// The policies in force.
#[derive(Debug, Clone, Copy)]
pub struct Policy<'a> {
    /// How an album is identified. Without one none is.
    pub identification: Option<&'a identify::Policy>,
    /// Where pictures are looked for, one for each role. Nobody is asked for one of a role
    /// that has none here.
    pub artwork: &'a [&'a ArtworkPolicy],
    /// The moment that the age of an answer is told by, in Unix milliseconds.
    pub now_ms: i64,
}

/// Somebody who can be asked, and is not switched off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderFacts {
    /// Their key.
    pub key: String,
    /// How their replies are read to identify an album, if they can.
    pub identifies: Option<String>,
    /// What they say of who made an album.
    pub credits: Option<CreditFacts>,
    /// Whether they say what an artist is and links to.
    pub links: bool,
    /// What they are asked for pictures for.
    pub pictures: BTreeSet<ArtworkRole>,
}

/// What a service says of who made an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditFacts {
    /// The version of how its documents are made.
    pub version: u32,
    /// The scheme of the releases that it is asked about by a match. There is none for one
    /// that is asked about the editions that such a release leads to.
    pub matches: Option<String>,
}

/// What is still to be asked. An answer that nothing was found satisfies a need as any other
/// does, and one that is partial, damaged or of another input does not.
pub fn needs(
    library: &LibraryFacts,
    policy: &Policy<'_>,
    providers: &[ProviderFacts],
) -> BTreeSet<Need> {
    let mut needs = BTreeSet::new();
    if let Some(policy) = policy.identification {
        needs.extend(library.identification(policy, providers));
    }
    let credits = library.matches.iter();
    needs.extend(credits.flat_map(|of| of.needs(providers)));
    for of in &library.pictures {
        let mut artwork = policy.artwork.iter();
        let artwork = artwork.find(|artwork| artwork.role() == of.role);
        let need = artwork.and_then(|artwork| of.need(artwork, policy.now_ms, providers));
        needs.extend(need.map(|need| Need {
            subject: library.subject(need.subject),
            ..need
        }));
    }
    needs
}

impl LibraryFacts {
    fn identification(&self, policy: &identify::Policy, providers: &[ProviderFacts]) -> Vec<Need> {
        let version = policy.recorded_version();
        let current: BTreeSet<Id> = self.releases.iter().map(|of| of.id).collect();
        let mut needs = Vec::new();
        for release in &self.releases {
            let id = self.resolved(release.id);
            // What it became has its files, and is identified by all of them.
            if id != release.id && current.contains(&id) {
                continue;
            }
            for provider in providers {
                let Some(reader) = &provider.identifies else {
                    continue;
                };
                let answer = release.decision.as_ref();
                if answer.is_some_and(|of| of.is_answer(policy, Some(reader))) {
                    continue;
                }
                let input = [&*release.evidence, version.as_bytes(), reader.as_bytes()];
                needs.push(Need {
                    subject: SubjectId::Release(id),
                    provider: provider.key.clone(),
                    operation: Operation::Identify,
                    input_version: InputVersion::of(input),
                });
            }
        }
        needs
    }

    /// What this is now. A chain that leads back to itself ends where it does.
    fn resolved(&self, id: Id) -> Id {
        let mut now = id;
        for _ in 0..self.successors.len() {
            match self.successors.get(&now) {
                Some(next) if *next != id => now = *next,
                _ => break,
            }
        }
        now
    }

    fn subject(&self, of: SubjectId) -> SubjectId {
        match of {
            SubjectId::Release(id) => SubjectId::Release(self.resolved(id)),
            SubjectId::Artist(id) => SubjectId::Artist(self.resolved(id)),
            of @ (SubjectId::Match(_) | SubjectId::Person(_) | SubjectId::Choice(_)) => of,
        }
    }
}

impl MatchFacts {
    fn needs(&self, providers: &[ProviderFacts]) -> Vec<Need> {
        let need = |provider: &ProviderFacts, operation, by: &str| Need {
            subject: SubjectId::Match(self.to.clone()),
            provider: provider.key.clone(),
            operation,
            input_version: InputVersion::of([
                self.to.scheme.as_bytes(),
                self.to.value.as_bytes(),
                by.as_bytes(),
            ]),
        };
        let asked = || {
            providers
                .iter()
                .filter_map(|of| Some((of, of.credits.as_ref()?)))
        };
        let mut needs = Vec::new();
        let mut names_editions = true;
        for (provider, of) in asked().filter(|(_, of)| of.matches.as_ref() == Some(&self.to.scheme))
        {
            let said = self.documents.get(&provider.key);
            if said.is_none_or(|said| said.version != of.version) {
                // The editions go by the release as it is going to be.
                names_editions = false;
                needs.push(need(provider, Operation::Credits, &of.version.to_string()));
            }
        }
        let is_of_editions = |key: &str| {
            let mut asked = asked();
            asked.any(|(provider, of)| provider.key == key && of.matches.is_none())
        };
        // The first of them says it. What one said that is not asked any more counts last.
        let place = |key: &str| {
            let place = providers.iter().position(|of| of.key == key);
            place.unwrap_or(providers.len())
        };
        let said = self.documents.iter().map(|(key, said)| (&**key, *said));
        let said = said.filter(|(key, _)| !is_of_editions(key));
        let release = said.min_by_key(|(key, _)| place(key));
        let release = release.filter(|(_, said)| said.is_found);
        let Some(release) = release.filter(|_| names_editions) else {
            return needs;
        };
        for (provider, of) in asked().filter(|(_, of)| of.matches.is_none()) {
            let basis = basis(release, (&provider.key, of.version), "");
            let choice = self.choices.get(&provider.key);
            if !choice.is_some_and(|of| of.is_whole && of.basis.starts_with(&basis)) {
                needs.push(need(provider, Operation::Editions, &basis));
            }
        }
        needs
    }
}

#[cfg(test)]
mod tests;
