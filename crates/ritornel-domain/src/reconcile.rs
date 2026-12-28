//! What makes two names one artist and two copies one album, from their
//! spelling and from what their albums are matched to. Nothing here changes a
//! key that is stored: the catalog leads one row to another by it, for as long
//! as it holds. See "Reconciliation" in docs/internals/identity.md.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::catalog::{apart_sides, kept_apart};
use crate::identify::is_placeholder_artist;
use crate::key::{ArtistIdKey, SourceItemKey};
use crate::library::{CreditedArtist, DiscSet, Item, Library, Ref, follow_merge};
use crate::normalize::{fold_accents, normalize};

/// The folders of `discs` as the discs of one release, unless a person keeps any
/// two of them apart or has answered about a file of them, or fewer than two are
/// left. A file that was added to the folder of one of them since, with that disc's
/// title, is on it too.
pub fn disc_set(
    library: &Library,
    release: &str,
    mut discs: Vec<(i64, Vec<SourceItemKey>)>,
) -> Option<DiscSet> {
    let place = |item: &Item| {
        let album = normalize(item.facts.album.as_deref().unwrap_or_default());
        (item.folder.clone(), album, item.lossless)
    };
    let on: HashMap<SourceItemKey, usize> = (0..)
        .zip(&discs)
        .flat_map(|(at, (_, files))| files.iter().map(move |file| (*file, at)))
        .collect();
    let mut places: HashMap<_, HashSet<usize>> = HashMap::new();
    for item in library.items.iter().filter(|item| !item.retired) {
        if let Some(disc) = on.get(&item.id) {
            places.entry(place(item)).or_default().insert(*disc);
        }
    }
    for (_, files) in &mut discs {
        files.clear();
    }
    for item in library.items.iter().filter(|item| !item.retired) {
        let beside = || match places
            .get(&place(item))
            .map(|on| on.iter().collect::<Vec<_>>())
        {
            Some(on) if on.len() == 1 => on.first().copied().copied(),
            _ => None,
        };
        let disc = on.get(&item.id).copied().or_else(beside);
        if let Some((_, files)) = disc.and_then(|disc| discs.get_mut(disc)) {
            files.push(item.id);
        }
    }
    discs.retain(|(_, files)| !files.is_empty());
    let sides = apart_sides(library);
    let is_apart = discs.iter().enumerate().any(|(at, (_, files))| {
        let others = discs.iter().skip(at + 1).flat_map(|(_, files)| files);
        !sides.is_empty()
            && others
                .clone()
                .any(|other| files.iter().any(|file| kept_apart(&sides, *file, *other)))
    });
    let mut files = discs.iter().flat_map(|(_, files)| files);
    let is_answered = files.any(|file| library.answered.contains(file));
    (discs.len() > 1 && !is_apart && !is_answered).then(|| DiscSet {
        release: release.to_owned(),
        discs,
    })
}

/// How far apart two copies' lengths of one track may be.
const SAME_TRACK_WITHIN_MS: u64 = 10_000;

/// The name without the article after its comma, as in `Moss Trio, The`.
fn before_article(name: &str) -> Option<&str> {
    let (before, article) = name.trim().rsplit_once(',')?;
    (article.trim().eq_ignore_ascii_case("the") && !before.trim().is_empty()).then(|| before.trim())
}

/// The key of `The X`, for an artist whose every spelling is `X, The`.
pub(crate) fn article_first(names: &[String]) -> Option<String> {
    let mut keys = names
        .iter()
        .map(|name| before_article(name).map(|name| normalize(&format!("The {name}"))));
    let first = keys.next()??;
    keys.all(|key| key.as_ref() == Some(&first))
        .then_some(first)
}

/// What the spellings of one name share: accents, an article and spaces are
/// left out. It tells names apart only where their ID is the same already.
fn kin_key(name: &str) -> String {
    let key = fold_accents(&normalize(before_article(name).unwrap_or(name)));
    let bare = key.strip_prefix("the ").unwrap_or(&key);
    bare.split(' ').collect()
}

/// Whether two names are spellings of one.
pub fn are_kin(one: &str, other: &str) -> bool {
    let key = kin_key(one);
    !key.is_empty() && key == kin_key(other)
}

/// The MusicBrainz ID that the artists of a matched release give this name.
/// There is none when two of them go by it, or one that stands for nobody.
pub(crate) fn credited_id<'a>(name: &str, artists: &'a [CreditedArtist]) -> Option<&'a str> {
    if is_placeholder_artist(name) {
        return None;
    }
    let mut named = artists.iter().filter(|artist| {
        are_kin(name, &artist.name)
            || artist
                .own_name
                .as_deref()
                .is_some_and(|own| are_kin(name, own))
    });
    let first = named.next()?;
    let id = first.mbid.as_deref().filter(|_| !first.placeholder)?;
    named
        .all(|other| other.mbid.as_deref() == Some(id))
        .then_some(id)
}

/// A track to tell copies by: its title as a key, and its length.
pub(crate) type CopiedTrack = (String, Option<i64>);

/// Whether two releases of one album are copies of it: at least half of the
/// shorter one's tracks are on the other, by title and length.
pub(crate) fn are_copies(one: &[CopiedTrack], other: &[CopiedTrack]) -> bool {
    let (short, long) = if one.len() <= other.len() {
        (one, other)
    } else {
        (other, one)
    };
    let mut left: Vec<&CopiedTrack> = long.iter().collect();
    let shared = short.iter().filter(|(title, length)| {
        let same = left.iter().position(|(other, of)| {
            let apart = length.zip(*of).map(|(a, b)| a.abs_diff(b));
            !title.is_empty() && title == other && apart.is_none_or(|ms| ms <= SAME_TRACK_WITHIN_MS)
        });
        same.map(|at| left.swap_remove(at)).is_some()
    });
    let shared = shared.count();
    shared > 0 && shared * 2 >= short.len()
}

/// Whether two releases have no track in common by its title. Nothing says so where
/// either has a track without one.
pub(crate) fn are_disjoint(one: &[CopiedTrack], other: &[CopiedTrack]) -> bool {
    let titles = |of: &[CopiedTrack]| -> Option<HashSet<String>> {
        let titles = of.iter().map(|(title, _)| title.clone());
        let titles = titles.map(|title| (!title.is_empty()).then_some(title));
        titles
            .collect::<Option<_>>()
            .filter(|of: &HashSet<_>| !of.is_empty())
    };
    let both = titles(one).zip(titles(other));
    both.is_some_and(|(one, other)| one.is_disjoint(&other))
}

/// An artist that may have a row already.
pub(crate) type ArtistRef = Ref<ArtistIdKey>;

/// Which artists are one, and which may not be. A person's word that two
/// are apart goes before all else.
#[derive(Debug, Default)]
pub(crate) struct ArtistRows<'a> {
    apart: &'a [(ArtistIdKey, ArtistIdKey)],
    into: HashMap<ArtistRef, ArtistRef>,
    /// The IDs of each artist, with those of all that were joined to them.
    ids: HashMap<ArtistRef, BTreeSet<&'a str>>,
}

impl<'a> ArtistRows<'a> {
    /// The rows by themselves, each with the IDs that files give it.
    pub(crate) fn new(
        apart: &'a [(ArtistIdKey, ArtistIdKey)],
        ids: HashMap<ArtistRef, BTreeSet<&'a str>>,
    ) -> Self {
        Self {
            apart,
            into: HashMap::new(),
            ids,
        }
    }

    fn root(&self, of: ArtistRef) -> ArtistRef {
        follow_merge(&self.into, of)
    }

    /// Joins two artists, unless a person said that they, or two that were joined to
    /// them, are apart.
    pub(crate) fn join(&mut self, from: ArtistRef, to: ArtistRef) -> bool {
        let (from, to) = (self.root(from), self.root(to));
        let mut apart = self.apart.iter();
        if apart.any(|(a, b)| {
            let pair = (self.root(Ref::Row(*a)), self.root(Ref::Row(*b)));
            [(from, to), (to, from)].contains(&pair)
        }) {
            return false;
        }
        if from != to {
            let ids = self.ids.remove(&from).unwrap_or_default();
            self.ids.entry(to).or_default().extend(ids);
            self.into.insert(from, to);
        }
        true
    }

    /// Adds what else says who an artist is.
    pub(crate) fn tell(&mut self, of: ArtistRef, ids: BTreeSet<&'a str>) {
        let of = self.root(of);
        self.ids.entry(of).or_default().extend(ids);
    }

    /// Joins two artists by how their names are written or matched, unless their IDs,
    /// with those of all that were joined to either, tell them apart.
    pub(crate) fn join_alike(&mut self, from: ArtistRef, to: ArtistRef) -> bool {
        let none = BTreeSet::new();
        let ids = |of| self.ids.get(&self.root(of)).unwrap_or(&none);
        let (one, other) = (ids(from), ids(to));
        let is_unknown = one.is_empty() || other.is_empty();
        let agree = is_unknown || one.is_subset(other) || other.is_subset(one);
        agree && self.join(from, to)
    }

    /// The merges a person made that hold. One of two artists whom files give
    /// different IDs does not.
    pub(crate) fn merged(
        &mut self,
        merges: &HashMap<ArtistIdKey, ArtistIdKey>,
    ) -> HashMap<ArtistIdKey, ArtistIdKey> {
        let mut merges: Vec<_> = merges.iter().map(|(from, to)| (*from, *to)).collect();
        merges.sort_unstable();
        merges.retain(|&(from, to)| {
            let (from, to) = (Ref::Row(from), Ref::Row(to));
            !self.are_two(from, to) && self.join(from, to)
        });
        merges.into_iter().collect()
    }

    fn are_two(&self, one: ArtistRef, other: ArtistRef) -> bool {
        let ids = |row| self.ids.get(&self.root(row)).filter(|ids| !ids.is_empty());
        let both = ids(one).zip(ids(other));
        both.is_some_and(|(one, other)| one.is_disjoint(other))
    }
}

/// The artists that a name is, by the releases it is credited on. `first` is
/// where the first file of a release came in the library.
#[derive(Debug, Default)]
pub(crate) struct NameIds<'a> {
    ids: HashMap<String, Vec<(&'a str, usize)>>,
}

impl<'a> NameIds<'a> {
    pub(crate) fn add(&mut self, name: &str, id: &'a str, first: usize) {
        let ids = self.ids.entry(name.to_owned()).or_default();
        match ids.iter_mut().find(|(known, _)| *known == id) {
            Some((_, seen)) => *seen = first.min(*seen),
            None => ids.push((id, first)),
        }
    }

    /// Every artist that a name is on some release.
    pub(crate) fn all(&self, name: &str) -> impl Iterator<Item = &'a str> {
        self.ids.get(name).into_iter().flatten().map(|(id, _)| *id)
    }

    /// The one artist that a name is on every release that says.
    pub(crate) fn only(&self, name: &str) -> Option<&'a str> {
        match self.ids.get(name)?.as_slice() {
            [(id, _)] => Some(id),
            _ => None,
        }
    }

    /// The artists of a name that is of several, each to have a row by their
    /// ID. The one that came first keeps the name's own row, unless files give
    /// the name with an ID (`tagged`): then all of them go by theirs.
    pub(crate) fn homonyms(&self, name: &str, tagged: Option<&HashSet<&str>>) -> Vec<&'a str> {
        let Some(ids) = self.ids.get(name) else {
            return Vec::new();
        };
        if let Some(tagged) = tagged {
            let is_other = ids.iter().any(|(id, _)| !tagged.contains(id));
            let is_several = is_other || tagged.len() > 1;
            let all = ids.iter().filter(|_| is_several).map(|(id, _)| *id);
            return all.collect();
        }
        let first = ids.iter().min_by_key(|(id, first)| (*first, *id));
        let others = ids.iter().filter(|id| Some(*id) != first);
        others.map(|(id, _)| *id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_name_are_kin() {
        for (one, other) in [
            ("Moss Trio", "The Moss Trio"),
            ("Moss Trio, The", "the moss trio"),
            ("Mossé Trio", "Mosse Trio"),
            ("MossTrio", "Moss Trio"),
        ] {
            assert!(are_kin(one, other), "{one} / {other}");
        }
        for (one, other) in [
            ("Moss Trio", "Moss Duo"),
            ("Vane, Iris", "Iris Vane"),
            ("Moss Trio", "Moss Trio Band"),
            ("", ""),
        ] {
            assert!(!are_kin(one, other), "{one} / {other}");
        }
    }

    #[test]
    fn only_an_article_after_a_comma_goes_first() {
        let first = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
            article_first(&names)
        };
        assert_eq!(first(&["Moss Trio, The"]).as_deref(), Some("the moss trio"));
        assert_eq!(first(&["Enter The"]), None);
        assert_eq!(first(&["Moss Trio, The", "Moss Trio The"]), None);
        assert_eq!(first(&["Vane, Iris"]), None);
        assert_eq!(first(&[", The"]), None);
    }

    #[test]
    fn name_that_two_credited_artists_share_has_no_id() {
        let artist = |name: &str, id: &str| CreditedArtist {
            name: name.to_owned(),
            own_name: None,
            placeholder: false,
            mbid: Some(id.to_owned()),
        };
        let one = [artist("The Moss Trio", "a"), artist("Iris Vane", "b")];
        assert_eq!(credited_id("Moss Trio", &one), Some("a"));
        assert_eq!(credited_id("Orla Finch", &one), None);
        let two = [artist("The Moss Trio", "a"), artist("Moss Trio", "b")];
        assert_eq!(credited_id("Moss Trio", &two), None);
        let nobody = [CreditedArtist {
            placeholder: true,
            ..artist("Moss Trio", "a")
        }];
        assert_eq!(credited_id("Moss Trio", &nobody), None);
        assert_eq!(credited_id("Various", &[artist("Various", "a")]), None);
    }

    #[test]
    fn copies_share_half_of_the_shorter() {
        let tracks = |titles: &[(&str, i64)]| -> Vec<CopiedTrack> {
            let tracks = titles.iter();
            tracks
                .map(|(title, ms)| ((*title).to_owned(), Some(*ms)))
                .collect()
        };
        let whole = tracks(&[("relay", 200_000), ("low sun", 180_000), ("tin", 90_000)]);
        assert!(are_copies(&whole, &tracks(&[("relay", 204_000)])));
        assert!(are_copies(
            &tracks(&[("relay", 200_000), ("other", 1)]),
            &whole
        ));
        assert!(!are_copies(&whole, &tracks(&[("relay", 240_000)])));
        assert!(!are_copies(&whole, &tracks(&[("fern", 200_000)])));
        assert!(!are_copies(&whole, &[]));
    }
}
