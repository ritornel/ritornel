//! The policy an album's release is identified by, as data.

use std::collections::HashSet;
use std::fmt;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use toml::{Table, Value};

/// The policy as shipped.
const SHIPPED: &str = include_str!("policy.toml");

const VERSION_7: &str = "7-83fce0362eeaa80b60f69e3da07c54c1770d99bf";

/// The recorded versions of the policies shipped before whose matches the shipped
/// one [keeps](Policy::keeps_matches_of). Whoever raises `version` decides
/// whether that still holds.
const SHIPPED_BEFORE: [&str; 2] = ["6-539dd2bb2d3c9af63699866a28a262b1c55825e6", VERSION_7];

/// The policy as shipped, read once. `None` only if it cannot be used, which the
/// tests would show.
static SHIPPED_POLICY: LazyLock<Option<Policy>> = LazyLock::new(|| Policy::shipped().ok());

/// How an album's release is identified: the steps to try, in order.
/// `policy.toml` beside this file says what each setting is for. There is
/// none that [`Policy::effective`] did not check.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy(Settings);

/// One step of a [`Policy`]. Only a policy gives one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step<'a> {
    /// Tries the identifiers in an album's files.
    FileIdentifier(FileIdentifier<'a>),
    /// Tries the IDs of an album's discs.
    DiscId(Discs<'a>),
    /// Tries the tables of contents of an album's discs.
    Toc {
        /// How.
        discs: Discs<'a>,
        /// Whether to try it only when no step before it found a release to
        /// test.
        only_without_candidate: bool,
    },
    /// Searches for the names of an album and its artist. It never attaches.
    Search {
        /// How what it finds is tested.
        discs: Discs<'a>,
        /// The most albums whose editions it looks at.
        max_albums: usize,
    },
}

/// The step that tries the identifiers in an album's files.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FileIdentifier<'a> {
    settings: &'a FileIdentifierSettings,
    limits: Limits<'a>,
}

/// A step that tries an album's discs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Discs<'a> {
    min_files: usize,
    outcome: Outcome,
    pub(super) representative: Representative,
    limits: Limits<'a>,
}

/// When a release fits, by a [`Policy`]. Its steps share one set of numbers. A
/// release that an ID names may also fit less than exactly, which one that was
/// found by its lengths may not.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits<'a> {
    pub(super) fit: &'a Thresholds,
    /// Whether an ID names the release.
    pub(super) named: bool,
    /// A direct link between releases allows only the length differences of an ID.
    pub(super) linked: bool,
    /// Whether a release has to be divided among its media as the files' own disc
    /// numbers say: one that is divided otherwise may have the same tracks.
    pub(super) by_numbers: bool,
}

impl Limits<'_> {
    /// How far a file's length may be from its track's.
    pub(super) fn length_tolerance_ms(self) -> u64 {
        let strict = self.fit.length_tolerance_ms;
        if self.named || self.linked {
            return strict.max(self.fit.named.length_tolerance_ms);
        }
        strict
    }

    /// Whether the last of so many tracks may be of any length.
    pub(super) fn frees_last_of(self, tracks: usize) -> bool {
        (self.named || self.linked) && tracks >= self.fit.named.free_last_length_from
    }
}

impl Step<'_> {
    /// Its kind, as the policy file names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::FileIdentifier(_) => "file_identifier",
            Self::DiscId(_) => "disc_id",
            Self::Toc { .. } => "toc",
            Self::Search { .. } => "search",
        }
    }

    /// Whether it may find a release whose identifier is of this scheme.
    pub fn may_find(self, scheme: &str) -> bool {
        match self {
            Self::FileIdentifier(step) => step.settings.schemes.iter().any(|of| of == scheme),
            Self::DiscId(_) | Self::Toc { .. } | Self::Search { .. } => true,
        }
    }

    /// The fewest files of an album that it looks a release up by.
    pub fn min_files(self) -> usize {
        match self {
            Self::FileIdentifier(step) => step.min_files(),
            Self::DiscId(step)
            | Self::Toc { discs: step, .. }
            | Self::Search { discs: step, .. } => step.min_files(),
        }
    }

    /// When a release fits, by how the step finds it.
    pub fn limits(&self) -> Limits<'_> {
        match self {
            Self::FileIdentifier(step) => step.limits(),
            Self::DiscId(step)
            | Self::Toc { discs: step, .. }
            | Self::Search { discs: step, .. } => step.limits(),
        }
    }

    /// The most that the step may do with a release that fits.
    pub fn outcome(self) -> Outcome {
        match self {
            Self::FileIdentifier(step) => step.settings.outcome,
            Self::DiscId(step)
            | Self::Toc { discs: step, .. }
            | Self::Search { discs: step, .. } => step.outcome,
        }
    }
}

impl<'a> FileIdentifier<'a> {
    /// The fewest files of an album that it looks a release up by. Any will do:
    /// they name the release, and the fit test only confirms it.
    pub fn min_files(self) -> usize {
        1
    }

    /// When a release fits.
    pub fn limits(self) -> Limits<'a> {
        self.limits
    }

    pub(super) fn settings(self) -> &'a FileIdentifierSettings {
        self.settings
    }
}

impl<'a> Discs<'a> {
    /// The fewest files of an album that it looks a release up by.
    pub fn min_files(self) -> usize {
        self.min_files
    }

    /// When a release fits.
    pub fn limits(self) -> Limits<'a> {
        self.limits
    }
}

/// A policy as it is read, which may be one that cannot be used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u32,
    /// When a release fits, however it was found.
    fit: Thresholds,
    #[serde(rename = "step")]
    steps: Vec<StepSettings>,
}

/// A step, by its kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StepSettings {
    FileIdentifier(FileIdentifierSettings),
    DiscId(DiscIdSettings),
    Toc(TocSettings),
    Search(SearchSettings),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileIdentifierSettings {
    on: bool,
    outcome: Outcome,
    /// The schemes of the identifiers to try, in order.
    pub schemes: Vec<String>,
    /// The most identifiers of one album to look up.
    pub max_identifiers: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscIdSettings {
    on: bool,
    /// The fewest files an album is looked up by.
    min_files: usize,
    outcome: Outcome,
    representative: Representative,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TocSettings {
    on: bool,
    /// The fewest files an album is looked up by.
    min_files: usize,
    outcome: Outcome,
    only_without_candidate: bool,
    representative: Representative,
}

/// There is no `outcome`: what is found by names alone is always asked about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchSettings {
    on: bool,
    /// The fewest files an album is looked up by.
    min_files: usize,
    max_albums: usize,
    representative: Representative,
}

/// Which of an album's releases that fit stands for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Representative {
    /// The one of the earliest year known, and then of the lowest identifier.
    Earliest,
}

/// What to do with a release that fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Attach it to the album.
    Attach,
    /// Ask the listener about it.
    Ask,
}

/// The numbers that the fit test decides by. Shares and likenesses are from
/// 0 to 1, and the least that passes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Thresholds {
    /// How far a file's length may be from its track's.
    pub length_tolerance_ms: u64,
    /// The share of titles that match, in order.
    pub titles: f64,
    /// How alike the artists' names are.
    pub artist: f64,
    /// How alike the album's names are.
    pub album: f64,
    /// How alike two titles are that match.
    pub title: f64,
    /// A title of more letters than this also matches one it is part of.
    pub contained_title_over: usize,
    /// What a likeness counts for that is found only without a note in
    /// brackets at the end of the album's name.
    pub without_note: f64,
    /// How many of the names that most files give are compared.
    pub names: usize,
    /// Files of various artists name more track artists than this.
    pub various_over: usize,
    /// And more than one for every so many files.
    pub various_files: usize,
    /// What is looser for a release that an ID names.
    pub named: NamedThresholds,
}

/// The numbers of the fit test that are looser for a release that an ID names,
/// be it in the files or of a disc of theirs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NamedThresholds {
    /// How far a file's length may be from its track's, where that is more than
    /// for any release.
    pub length_tolerance_ms: u64,
    /// The last of this many tracks or more may be of any length.
    pub free_last_length_from: usize,
}

/// Why a policy cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError(pub(crate) String);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyError {}

impl PolicyError {
    pub(crate) fn unreadable(error: toml::de::Error) -> Self {
        Self(error.message().to_owned())
    }
}

impl Policy {
    /// The policy as shipped.
    pub fn shipped() -> Result<Self, PolicyError> {
        Self::effective(&Table::new())
    }

    /// The policy in force: the shipped one with `overrides` laid over it.
    /// Those are the limits of the fit test, a table for each step to change,
    /// by its kind, with only the settings that differ, and the order to try
    /// the steps in, which names each, but for `search` where that is the last:
    ///
    /// ```toml
    /// fit.titles = 0.95
    /// order = ["disc_id", "file_identifier", "toc", "search"]
    ///
    /// [file_identifier]
    /// max_identifiers = 2
    /// ```
    pub fn effective(overrides: &Table) -> Result<Self, PolicyError> {
        Self::read(SHIPPED, overrides)
    }

    fn read(policy: &str, overrides: &Table) -> Result<Self, PolicyError> {
        let mut policy: Table = policy.parse().map_err(PolicyError::unreadable)?;
        for (kind, changes) in overrides {
            if kind == "order" {
                put_in_order(&mut policy, changes)?;
                continue;
            }
            if kind == "fit" {
                lay_over(
                    &mut policy,
                    &Table::from_iter([(kind.clone(), changes.clone())]),
                );
                continue;
            }
            let steps = policy.get_mut("step").and_then(Value::as_array_mut);
            let step = steps
                .into_iter()
                .flatten()
                .find(|step| step.get("kind").and_then(Value::as_str) == Some(kind));
            let (Some(Value::Table(step)), Value::Table(changes)) = (step, changes) else {
                return Err(PolicyError(format!("there is no step `{kind}` to change")));
            };
            if changes.contains_key("kind") {
                return Err(PolicyError(format!("`{kind}` cannot become another step")));
            }
            lay_over(step, changes);
        }
        let given = Value::Table(policy.clone());
        let policy: Settings = policy.try_into().map_err(PolicyError::unreadable)?;
        // Reading alone takes some settings in another form, such as a list
        // for a table with its values in order.
        let read = Value::try_from(&policy).map_err(|error| PolicyError(error.to_string()))?;
        same_form(&given, &read, "the policy")?;
        policy.check()?;
        Ok(Self(policy))
    }

    /// The steps that are on, in the order to try them.
    pub fn steps(&self) -> impl Iterator<Item = Step<'_>> {
        let named = Limits {
            named: true,
            ..self.limits()
        };
        self.0.steps.iter().filter_map(move |step| match step {
            StepSettings::FileIdentifier(step) => {
                step.on.then_some(Step::FileIdentifier(FileIdentifier {
                    settings: step,
                    limits: named,
                }))
            }
            StepSettings::DiscId(step) => step.on.then_some(Step::DiscId(Discs {
                min_files: step.min_files,
                outcome: step.outcome,
                representative: step.representative,
                limits: named,
            })),
            StepSettings::Toc(step) => step.on.then_some(Step::Toc {
                discs: Discs {
                    min_files: step.min_files,
                    outcome: step.outcome,
                    representative: step.representative,
                    limits: self.limits(),
                },
                only_without_candidate: step.only_without_candidate,
            }),
            StepSettings::Search(step) => step.on.then_some(Step::Search {
                discs: Discs {
                    min_files: step.min_files,
                    outcome: Outcome::Ask,
                    representative: step.representative,
                    limits: self.limits_by_numbers(),
                },
                max_albums: step.max_albums,
            }),
        })
    }

    /// When a release fits [exactly](super::Fit::Exact), which is asked of one
    /// that no ID in the files or of their discs names.
    pub fn limits(&self) -> Limits<'_> {
        Limits {
            fit: &self.0.fit,
            named: false,
            linked: false,
            by_numbers: false,
        }
    }

    /// For two editions linked directly across services. Pressings can differ
    /// in length, but a link alone excuses no difference in names or versions.
    pub fn link_limits(&self) -> Limits<'_> {
        Limits {
            linked: true,
            ..self.limits()
        }
    }

    /// Strict limits, including disc numbers, for a release found by name or
    /// picked by the listener.
    pub fn limits_by_numbers(&self) -> Limits<'_> {
        Limits {
            by_numbers: true,
            ..self.limits()
        }
    }

    /// What to record with what this policy decided about a release, such as
    /// `1-` and 40 hex digits: the shipped version, and a hash of every
    /// setting in force. The same settings always give the same value, however
    /// they were written, and others give another.
    pub fn recorded_version(&self) -> String {
        // As JSON, a policy has one text, with each setting under its name in
        // the file. Numbers, words and lists always have one.
        let settings = serde_json::to_string(&self.0).unwrap_or_default();
        let digest = Sha1::digest(settings);
        let digits = digest.iter().map(|byte| format!("{byte:02x}"));
        format!("{}-{}", self.0.version, digits.collect::<String>())
    }

    /// Version 8 adds only a name search, which skips existing suggestions.
    pub fn keeps_toc_suggestion_of(&self, recorded: &str) -> bool {
        recorded == VERSION_7 && self.keeps_matches_of(recorded)
    }

    /// Whether a match that was attached or a tie that was found under the policy
    /// of this recorded version stands as if this one had decided it. That is so
    /// of the policy as shipped and the two before it: what fitted then fits
    /// exactly now, but for kinds of version that version 6 did not read or that
    /// two titles differ by, and nothing is searched for once there is either.
    /// Only what is yet to be settled may fare better.
    pub fn keeps_matches_of(&self, recorded: &str) -> bool {
        SHIPPED_BEFORE.contains(&recorded) && SHIPPED_POLICY.as_ref() == Some(self)
    }
}

impl Settings {
    /// What strict reading alone does not see.
    fn check(&self) -> Result<(), PolicyError> {
        let refused = |what: &str| Err(PolicyError(what.to_owned()));
        if self.version == 0 {
            return refused("`version` counts from 1");
        }
        self.fit.check()?;
        if self.steps.is_empty() {
            return refused("there are no steps");
        }
        let mut kinds = HashSet::new();
        for step in &self.steps {
            if !kinds.insert(std::mem::discriminant(step)) {
                return refused("there are two steps of one kind");
            }
            match step {
                StepSettings::FileIdentifier(step) => {
                    let mut schemes = HashSet::new();
                    let is_word = |of: &str| !of.is_empty() && !of.contains(char::is_whitespace);
                    let good = |of: &String| is_word(of) && schemes.insert(of.clone());
                    if step.schemes.is_empty() || !step.schemes.iter().all(good) {
                        return refused("`schemes` needs one word at least, and each once");
                    }
                    counts("max_identifiers", step.max_identifiers, 100)?;
                }
                StepSettings::DiscId(DiscIdSettings { min_files, .. })
                | StepSettings::Toc(TocSettings { min_files, .. }) => {
                    counts("min_files", *min_files, 1_000)?;
                }
                StepSettings::Search(step) => {
                    counts("min_files", step.min_files, 1_000)?;
                    counts("max_albums", step.max_albums, MOST_ALBUMS)?;
                }
            }
        }
        Ok(())
    }
}

impl Thresholds {
    fn check(&self) -> Result<(), PolicyError> {
        let refused = |what: &str| Err(PolicyError(what.to_owned()));
        for (setting, value) in [
            ("names", self.names),
            ("various_files", self.various_files),
            ("free_last_length_from", self.named.free_last_length_from),
        ] {
            counts(setting, value, 1_000)?;
        }
        if self.contained_title_over > 1_000 || self.various_over > 1_000 {
            return refused("`contained_title_over` and `various_over` are 1000 at most");
        }
        if self.length_tolerance_ms.max(self.named.length_tolerance_ms) > 60_000 {
            return refused("`length_tolerance_ms` is 60000 at most");
        }
        let shares = [
            self.titles,
            self.artist,
            self.album,
            self.title,
            self.without_note,
        ];
        if !shares.iter().all(|share| *share > 0.0 && *share <= 1.0) {
            return refused(
                "`titles`, `artist`, `album`, `title` and `without_note` are over 0, and 1 at \
                 most",
            );
        }
        Ok(())
    }
}

/// The most albums that a search may look at the editions of, each by a request
/// after the one that searches. So no album costs more than four.
const MOST_ALBUMS: usize = 3;

/// Refuses a number that is not from 1 to `most`.
fn counts(setting: &str, value: usize, most: usize) -> Result<(), PolicyError> {
    if (1..=most).contains(&value) {
        return Ok(());
    }
    Err(PolicyError(format!("`{setting}` is from 1 to {most}")))
}

/// The step that an order need not name, and that is then the last: orders were
/// written before there was one, and a server has to start with those.
const LAST_UNLESS_NAMED: &str = "search";

/// Puts the steps in the order that names them.
fn put_in_order(policy: &mut Table, order: &Value) -> Result<(), PolicyError> {
    let Some(steps) = policy.get_mut("step").and_then(Value::as_array_mut) else {
        return Err(PolicyError("there are no steps".to_owned()));
    };
    let kind_of = |step: &Value| step.get("kind").cloned();
    let mut left = std::mem::take(steps);
    for kind in order.as_array().into_iter().flatten() {
        let named = left
            .iter()
            .position(|step| kind_of(step).as_ref() == Some(kind));
        steps.extend(named.map(|at| left.remove(at)));
    }
    let as_many = order
        .as_array()
        .is_some_and(|order| order.len() == steps.len());
    let may_be_left = |step: &Value| {
        let kind = kind_of(step);
        kind.as_ref().and_then(Value::as_str) == Some(LAST_UNLESS_NAMED)
    };
    if as_many && left.iter().all(may_be_left) {
        steps.append(&mut left);
        return Ok(());
    }
    Err(PolicyError("`order` names each step once".to_owned()))
}

/// Lays `changes` over `settings`: a table over a table, and anything else in
/// place of what was there.
fn lay_over(settings: &mut Table, changes: &Table) {
    for (key, change) in changes {
        match (settings.get_mut(key), change) {
            (Some(Value::Table(settings)), Value::Table(changes)) => lay_over(settings, changes),
            _ => {
                settings.insert(key.clone(), change.clone());
            }
        }
    }
}

/// Whether each setting was given in the form it is written in.
fn same_form(given: &Value, read: &Value, name: &str) -> Result<(), PolicyError> {
    match (given, read) {
        (Value::Table(given), Value::Table(read)) => given.iter().try_for_each(|(name, given)| {
            read.get(name)
                .map_or(Ok(()), |read| same_form(given, read, name))
        }),
        (Value::Array(given), Value::Array(read)) => {
            let mut pairs = given.iter().zip(read);
            pairs.try_for_each(|(given, read)| same_form(given, read, name))
        }
        // A whole number will do for one with a point.
        (Value::Integer(_), Value::Float(_)) => Ok(()),
        _ if given.same_type(read) => Ok(()),
        _ => Err(PolicyError(format!(
            "`{name}` is a {}, not a {}",
            read.type_str(),
            given.type_str()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effective(overrides: &str) -> Result<Policy, PolicyError> {
        Policy::effective(&overrides.parse().unwrap())
    }

    fn shipped() -> Policy {
        effective("").unwrap()
    }

    fn step(overrides: &str) -> FileIdentifierSettings {
        let policy = effective(overrides).unwrap();
        let found = policy.steps().find_map(|step| match step {
            Step::FileIdentifier(step) => Some(step.settings().clone()),
            _ => None,
        });
        found.unwrap()
    }

    fn names(overrides: &str) -> Vec<&'static str> {
        let policy = effective(overrides).unwrap();
        policy.steps().map(Step::name).collect()
    }

    /// This does not compile when a policy or a step can be read by itself,
    /// which would go round the checks: each would then have both.
    #[test]
    fn policy_is_read_with_its_checks_alone() {
        trait Unreadable<By> {
            const IS: bool = true;
        }
        impl<T> Unreadable<()> for T {}
        impl<T: serde::de::DeserializeOwned> Unreadable<u8> for T {}
        const { assert!(<Policy as Unreadable<_>>::IS && <Step<'static> as Unreadable<_>>::IS) };
    }

    #[test]
    fn shipped_policy_attaches_what_the_files_name() {
        let step = step("");
        assert_eq!(step.outcome, Outcome::Attach);
        assert_eq!(step.schemes, ["musicbrainz:release"]);
        assert_eq!(step.max_identifiers, 4);
        let Thresholds {
            length_tolerance_ms,
            titles,
            artist,
            album,
            named,
            ..
        } = shipped().0.fit;
        assert_eq!(length_tolerance_ms, 3_000);
        assert_eq!((titles, artist, album), (0.9, 0.8, 0.8));
        assert_eq!(named.length_tolerance_ms, 8_000);
        assert_eq!(named.free_last_length_from, 3);
    }

    #[test]
    fn discs_come_after_identifiers_in_the_files() {
        assert_eq!(names(""), ["file_identifier", "disc_id", "toc", "search"]);
        let shipped = shipped();
        let outcomes: Vec<_> = shipped.steps().map(Step::outcome).collect();
        let (attach, ask) = (Outcome::Attach, Outcome::Ask);
        assert_eq!(outcomes, [attach, attach, ask, ask]);
        let least: Vec<_> = shipped.steps().map(Step::min_files).collect();
        assert_eq!(least, [1, 3, 3, 3]);
        let toc = shipped.steps().nth(2);
        let waits = |step| {
            matches!(
                step,
                Step::Toc {
                    only_without_candidate: true,
                    ..
                }
            )
        };
        assert!(toc.is_some_and(waits));
        let last = shipped.steps().last();
        assert!(matches!(last, Some(Step::Search { max_albums: 3, .. })));
    }

    #[test]
    fn step_that_is_off_is_not_given() {
        let all = ["file_identifier", "disc_id", "toc", "search"];
        for off in all {
            let mut left = all.to_vec();
            left.retain(|step| *step != off);
            assert_eq!(names(&format!("[{off}]\non = false")), left);
        }
    }

    #[test]
    fn steps_can_be_put_in_another_order() {
        let order = |order: &str| format!("order = {order}\ntoc.on = true");
        for (given, expected) in [
            (
                r#"["disc_id", "toc", "search", "file_identifier"]"#,
                ["disc_id", "toc", "search", "file_identifier"],
            ),
            // As a hub's file has it from before there was a search.
            (
                r#"["disc_id", "toc", "file_identifier"]"#,
                ["disc_id", "toc", "file_identifier", "search"],
            ),
            (
                r#"["file_identifier", "disc_id", "toc", "search"]"#,
                ["file_identifier", "disc_id", "toc", "search"],
            ),
        ] {
            assert_eq!(names(&order(given)), expected);
        }
        // Each keeps its own settings, wherever it is.
        let turned = r#"
            order = ["toc", "disc_id", "file_identifier", "search"]
            toc.outcome = "attach"
            disc_id.outcome = "ask"
            "#;
        let turned = effective(turned).unwrap();
        let outcomes: Vec<_> = turned.steps().map(Step::outcome).collect();
        let (attach, ask) = (Outcome::Attach, Outcome::Ask);
        assert_eq!(outcomes, [attach, ask, attach, ask]);
        for wrong in [
            "\"toc\"",
            "[]",
            r#"["toc", "disc_id", "search", "search"]"#,
            r#"["toc", "disc_id", "file_identifier", "search", "toc"]"#,
            r#"["toc", "disc_id", "file_identifier", "name_search"]"#,
            r#"["toc", "disc_id", "file_identifier", "search", 1]"#,
        ] {
            let error = effective(&order(wrong)).unwrap_err().to_string();
            assert_eq!(error, "`order` names each step once", "{wrong}");
        }
    }

    #[test]
    fn override_changes_only_what_it_names() {
        let changed = effective(
            r#"
            fit.titles = 1

            [file_identifier]
            outcome = "ask"
            schemes = ["discogs:release"]
            "#,
        );
        let mut expected = shipped();
        expected.0.fit.titles = 1.0;
        let StepSettings::FileIdentifier(step) = &mut expected.0.steps[0] else {
            panic!("the first step is another");
        };
        step.outcome = Outcome::Ask;
        step.schemes = vec!["discogs:release".to_owned()];
        assert_eq!(changed, Ok(expected));
    }

    #[test]
    fn override_of_what_is_not_there_is_an_error() {
        for (overrides, why) in [
            ("[name_search]", "no step `name_search`"),
            ("version = 2", "no step `version`"),
            ("file_identifier = true", "no step `file_identifier`"),
            ("[file_identifier]\nkind = \"x\"", "another step"),
            ("[file_identifier]\noff = true", "unknown field `off`"),
            ("fit.title_share = 1", "unknown field `title_share`"),
            ("fit = 1", "invalid type"),
            // The steps have none of their own.
            ("[file_identifier]\nfit.titles = 1", "unknown field `fit`"),
            ("[disc_id]\nfit.titles = 1", "unknown field `fit`"),
            ("[toc]\nfit.titles = 1", "unknown field `fit`"),
            (
                "[file_identifier]\noutcome = \"take\"",
                "unknown variant `take`",
            ),
            ("[file_identifier]\nmax_identifiers = -1", "invalid value"),
            ("[file_identifier]\nmax_identifiers = 0", "from 1 to 100"),
            ("[disc_id]\nmin_files = 0", "`min_files` is from 1 to 1000"),
            ("[toc]\nmin_files = 1001", "`min_files` is from 1 to 1000"),
            (
                "[file_identifier]\nmin_files = 3",
                "unknown field `min_files`",
            ),
            ("fit.min_files = 3", "unknown field `min_files`"),
            ("fit.titles = 0", "over 0"),
            ("fit.album = 1.01", "1 at most"),
            ("fit.artist = nan", "over 0"),
            ("fit.names = 0", "`names` is from 1"),
            ("fit.various_files = 0", "`various_files` is from 1"),
            (
                "fit.various_files = 4611686018427387904",
                "`various_files` is from 1",
            ),
            ("fit.various_over = 1001", "1000 at most"),
            ("fit.contained_title_over = 1001", "1000 at most"),
            ("fit.length_tolerance_ms = 60001", "60000 at most"),
            ("fit.named.length_tolerance_ms = 60001", "60000 at most"),
            (
                "fit.named.free_last_length_from = 0",
                "`free_last_length_from` is from 1",
            ),
            ("fit.named.titles = 0.8", "unknown field `titles`"),
            ("fit.named = [8000, 3]", "`named` is a table"),
            ("fit.without_note = 0", "over 0"),
            ("fit.without_note = 1.1", "1 at most"),
            ("fit.title = 1.1", "1 at most"),
            ("[file_identifier]\noutcome = { ask = [] }", "invalid type"),
            (
                "fit = [3000, 0.9, 0.8, 0.8, 0.8, 4, 0.97, 3, 2, 3, [8000, 3]]",
                "`fit` is a table",
            ),
            ("[disc_id]\nschemes = [\"a\"]", "unknown field `schemes`"),
            (
                "[disc_id]\nrepresentative = \"latest\"",
                "unknown variant `latest`",
            ),
            ("[toc]\nowned = true", "unknown field `owned`"),
            ("[toc]\nonly_without_candidate = 1", "invalid type"),
            (
                "[disc_id]\nonly_without_candidate = true",
                "unknown field `only_without_candidate`",
            ),
            // What is found by names alone is never attached.
            ("[search]\noutcome = \"attach\"", "unknown field `outcome`"),
            ("[search]\noutcome = \"ask\"", "unknown field `outcome`"),
            ("[search]\nmin_files = 0", "`min_files` is from 1 to 1000"),
            ("[search]\nmax_albums = 4", "`max_albums` is from 1 to 3"),
            ("[file_identifier]\nschemes = []", "one word"),
            ("[file_identifier]\nschemes = [\"\"]", "one word"),
            ("[file_identifier]\nschemes = [\"  \"]", "one word"),
            ("[file_identifier]\nschemes = [\"a \"]", "one word"),
            ("[file_identifier]\nschemes = [\"a\", \"a\"]", "each once"),
        ] {
            let error = effective(overrides).unwrap_err().to_string();
            assert!(error.contains(why), "{overrides}: {error}");
        }
    }

    #[test]
    fn numbers_have_a_least_and_a_most() {
        for (setting, most) in [
            ("max_identifiers", 100),
            ("fit.names", 1_000),
            ("fit.various_files", 1_000),
            ("fit.various_over", 1_000),
            ("fit.contained_title_over", 1_000),
            ("fit.length_tolerance_ms", 60_000),
            ("fit.named.length_tolerance_ms", 60_000),
            ("fit.named.free_last_length_from", 1_000),
        ] {
            let of = if setting.starts_with("fit") {
                ""
            } else {
                "file_identifier."
            };
            let set = |value: u32| effective(&format!("{of}{setting} = {value}"));
            set(1).unwrap();
            set(most).unwrap();
            set(most + 1).unwrap_err();
        }
    }

    #[test]
    fn policy_file_is_read_strictly() {
        let read = |policy: &str| Policy::read(policy, &Table::new());
        for (from, to, why) in [
            ("version = 8", "version = 0", "counts from 1"),
            ("version = 8", "", "missing field `version`"),
            (
                "version = 8",
                "version = 8\nname = \"x\"",
                "unknown field `name`",
            ),
            (
                "\"file_identifier\"",
                "\"name_search\"",
                "unknown variant `name_search`",
            ),
            ("on = true", "", "missing field `on`"),
            (
                "on = true",
                "on = true\nweight = 2",
                "unknown field `weight`",
            ),
            ("titles = 0.9", "", "missing field `titles`"),
            (
                "only_without_candidate = true",
                "",
                "missing field `only_without_candidate`",
            ),
            (
                "representative = \"earliest\"",
                "",
                "missing field `representative`",
            ),
        ] {
            assert!(SHIPPED.contains(from));
            let error = read(&SHIPPED.replacen(from, to, 1)).unwrap_err();
            assert!(error.to_string().contains(why), "{to}: {error}");
        }
        let (head, step) = SHIPPED.split_once("[[step]]").unwrap();
        let none = read(&format!("step = []\n{head}")).unwrap_err();
        assert_eq!(none.to_string(), "there are no steps");
        let twice = format!("{head}[[step]]{step}[[step]]{step}");
        assert_eq!(
            read(&twice).unwrap_err().to_string(),
            "there are two steps of one kind"
        );
    }

    #[test]
    fn recorded_version_changes_with_the_policy_alone() {
        let recorded = |overrides: &str| effective(overrides).unwrap().recorded_version();
        let shipped = shipped().recorded_version();
        let (version, digest) = shipped.split_once('-').unwrap();
        assert_eq!((version, digest.len()), ("8", 40));
        // The same settings, however they are written.
        for same in [
            "[file_identifier]",
            "fit.titles = 0.90\nfile_identifier.on = true",
            "fit = { titles = 0.9 }",
            "order = [\"file_identifier\", \"disc_id\", \"toc\", \"search\"]",
        ] {
            assert_eq!(recorded(same), shipped, "{same}");
        }
        let mut seen = HashSet::from([shipped.clone()]);
        for (setting, value) in [
            ("on", "false"),
            ("outcome", "\"ask\""),
            ("schemes", "[\"discogs:release\", \"musicbrainz:release\"]"),
            ("schemes", "[\"discogs:release\"]"),
            ("max_identifiers", "5"),
            ("fit.length_tolerance_ms", "3001"),
            ("fit.titles", "0.91"),
            ("fit.artist", "0.81"),
            ("fit.album", "0.81"),
            ("fit.title", "0.81"),
            ("fit.contained_title_over", "5"),
            ("fit.without_note", "0.98"),
            ("fit.names", "4"),
            ("fit.various_over", "3"),
            ("fit.various_files", "4"),
            ("fit.named.length_tolerance_ms", "8001"),
            ("fit.named.free_last_length_from", "4"),
        ] {
            let of = if setting.starts_with("fit") {
                ""
            } else {
                "file_identifier."
            };
            let changed = recorded(&format!("{of}{setting} = {value}"));
            assert!(seen.insert(changed), "{setting} = {value}");
        }
        for (step, outcome) in [("disc_id", "ask"), ("toc", "attach")] {
            let outcome = format!("outcome = \"{outcome}\"");
            for change in ["on = false", &outcome, "min_files = 4"] {
                let changed = recorded(&format!("[{step}]\n{change}"));
                assert!(seen.insert(changed), "{step}: {change}");
            }
        }
        let turned = recorded("order = [\"disc_id\", \"file_identifier\", \"toc\", \"search\"]");
        assert!(seen.insert(turned));
        // And with the shipped version, whatever it changed.
        let next = SHIPPED.replacen("version = 8", "version = 9", 1);
        let next = Policy::read(&next, &Table::new()).unwrap();
        assert!(next.recorded_version().starts_with("9-"));
        assert!(seen.insert(next.recorded_version()));
    }

    /// A new value for the same settings would make every album decided
    /// before look as if another policy had decided it.
    #[test]
    fn recorded_version_of_the_shipped_policy_is_known() {
        assert_eq!(
            shipped().recorded_version(),
            "8-dbab30e9658f42c2d3643cfdd666cef6749bf4e5"
        );
    }

    /// Whoever changes the policy decides anew what it keeps.
    #[test]
    fn matches_of_the_policy_before_are_kept_as_shipped_alone() {
        let before = "7-83fce0362eeaa80b60f69e3da07c54c1770d99bf";
        for kept in ["6-539dd2bb2d3c9af63699866a28a262b1c55825e6", before] {
            assert!(shipped().keeps_matches_of(kept), "{kept}");
        }
        for other in [
            "6-539dd2bb",
            "5-539dd2bb2d3c9af63699866a28a262b1c55825e6",
            "",
        ] {
            assert!(!shipped().keeps_matches_of(other), "{other}");
        }
        assert!(
            effective("fit.titles = 0.9")
                .unwrap()
                .keeps_matches_of(before)
        );
        for changed in ["fit.titles = 0.95", "toc.on = false", "fit.names = 4"] {
            let policy = effective(changed).unwrap();
            assert!(!policy.keeps_matches_of(before), "{changed}");
        }
    }
}
