//! The policy an album's release is identified by, as data.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use toml::{Table, Value};

/// The policy as shipped.
const SHIPPED: &str = include_str!("policy.toml");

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
}

/// The step that tries the identifiers in an album's files.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FileIdentifier<'a>(&'a FileIdentifierSettings);

/// A step that tries an album's discs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Discs<'a> {
    outcome: Outcome,
    pub(super) representative: Representative,
    fit: &'a Thresholds,
}

/// When a release fits, by one step of a [`Policy`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits<'a>(pub(super) &'a Thresholds);

impl Step<'_> {
    /// Its kind, as the policy file names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::FileIdentifier(_) => "file_identifier",
            Self::DiscId(_) => "disc_id",
            Self::Toc { .. } => "toc",
        }
    }

    /// Whether it may find a release whose identifier is of this scheme.
    pub fn may_find(self, scheme: &str) -> bool {
        match self {
            Self::FileIdentifier(step) => step.0.schemes.iter().any(|of| of == scheme),
            Self::DiscId(_) | Self::Toc { .. } => true,
        }
    }

    /// The most that the step may do with a release that fits.
    pub fn outcome(self) -> Outcome {
        match self {
            Self::FileIdentifier(step) => step.0.outcome,
            Self::DiscId(step) | Self::Toc { discs: step, .. } => step.outcome,
        }
    }
}

impl<'a> Step<'a> {
    /// When a release fits, by this step.
    pub fn limits(self) -> Limits<'a> {
        match self {
            Self::FileIdentifier(step) => step.limits(),
            Self::DiscId(step) | Self::Toc { discs: step, .. } => step.limits(),
        }
    }
}

impl<'a> FileIdentifier<'a> {
    /// When a release fits.
    pub fn limits(self) -> Limits<'a> {
        Limits(&self.0.fit)
    }

    pub(super) fn settings(self) -> &'a FileIdentifierSettings {
        self.0
    }
}

impl<'a> Discs<'a> {
    /// When a release fits.
    pub fn limits(self) -> Limits<'a> {
        Limits(self.fit)
    }
}

/// A policy as it is read, which may be one that cannot be used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u32,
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
    /// When a release fits.
    pub fit: Thresholds,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscIdSettings {
    on: bool,
    outcome: Outcome,
    representative: Representative,
    fit: Thresholds,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TocSettings {
    on: bool,
    outcome: Outcome,
    only_without_candidate: bool,
    representative: Representative,
    fit: Thresholds,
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
    /// The fewest files an album is compared with.
    pub min_files: usize,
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
}

/// Why a policy cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError(String);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyError {}

impl Policy {
    /// The policy as shipped.
    pub fn shipped() -> Result<Self, PolicyError> {
        Self::effective(&Table::new())
    }

    /// The policy in force: the shipped one with `overrides` laid over it.
    /// Those are a table for each step to change, by its kind, with only the
    /// settings that differ:
    ///
    /// ```toml
    /// [file_identifier]
    /// schemes = ["discogs:release"]
    /// fit.titles = 0.95
    /// ```
    pub fn effective(overrides: &Table) -> Result<Self, PolicyError> {
        Self::read(SHIPPED, overrides)
    }

    fn read(policy: &str, overrides: &Table) -> Result<Self, PolicyError> {
        let mut policy: Table = policy.parse().map_err(unreadable)?;
        for (kind, changes) in overrides {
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
        let policy: Settings = policy.try_into().map_err(unreadable)?;
        // Reading alone takes some settings in another form, such as a list
        // for a table with its values in order.
        let read = Value::try_from(&policy).map_err(|error| PolicyError(error.to_string()))?;
        same_form(&given, &read, "the policy")?;
        policy.check()?;
        Ok(Self(policy))
    }

    /// The steps that are on, in the order to try them.
    pub fn steps(&self) -> impl Iterator<Item = Step<'_>> {
        self.0.steps.iter().filter_map(|step| match step {
            StepSettings::FileIdentifier(step) => step
                .on
                .then_some(Step::FileIdentifier(FileIdentifier(step))),
            StepSettings::DiscId(step) => step.on.then_some(Step::DiscId(Discs {
                outcome: step.outcome,
                representative: step.representative,
                fit: &step.fit,
            })),
            StepSettings::Toc(step) => step.on.then_some(Step::Toc {
                discs: Discs {
                    outcome: step.outcome,
                    representative: step.representative,
                    fit: &step.fit,
                },
                only_without_candidate: step.only_without_candidate,
            }),
        })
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
}

impl Settings {
    /// What strict reading alone does not see.
    fn check(&self) -> Result<(), PolicyError> {
        let refused = |what: &str| Err(PolicyError(what.to_owned()));
        if self.version == 0 {
            return refused("`version` counts from 1");
        }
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
                    step.fit.check()?;
                }
                StepSettings::DiscId(step) => step.fit.check()?,
                StepSettings::Toc(step) => step.fit.check()?,
            }
        }
        Ok(())
    }
}

impl Thresholds {
    fn check(&self) -> Result<(), PolicyError> {
        let refused = |what: &str| Err(PolicyError(what.to_owned()));
        for (setting, value) in [
            ("min_files", self.min_files),
            ("names", self.names),
            ("various_files", self.various_files),
        ] {
            counts(setting, value, 1_000)?;
        }
        if self.contained_title_over > 1_000 || self.various_over > 1_000 {
            return refused("`contained_title_over` and `various_over` are 1000 at most");
        }
        if self.length_tolerance_ms > 60_000 {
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

/// Refuses a number that is not from 1 to `most`.
fn counts(setting: &str, value: usize, most: usize) -> Result<(), PolicyError> {
    if (1..=most).contains(&value) {
        return Ok(());
    }
    Err(PolicyError(format!("`{setting}` is from 1 to {most}")))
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

fn unreadable(error: toml::de::Error) -> PolicyError {
    PolicyError(error.message().to_owned())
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
            Step::DiscId(_) | Step::Toc { .. } => None,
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
    fn shipped_policy_suggests_what_the_files_name() {
        let step = step("");
        assert_eq!(step.outcome, Outcome::Ask);
        assert_eq!(step.schemes, ["musicbrainz:release", "discogs:release"]);
        assert_eq!(step.max_identifiers, 4);
        let Thresholds {
            min_files,
            length_tolerance_ms,
            titles,
            artist,
            album,
            ..
        } = step.fit;
        assert_eq!((min_files, length_tolerance_ms), (3, 3_000));
        assert_eq!((titles, artist, album), (0.9, 0.8, 0.8));
    }

    #[test]
    fn discs_come_after_identifiers_in_the_files() {
        assert_eq!(names(""), ["file_identifier", "disc_id", "toc"]);
        let shipped = shipped();
        let outcomes: Vec<_> = shipped.steps().map(Step::outcome).collect();
        assert_eq!(outcomes, [Outcome::Ask; 3]);
        let last = shipped.steps().last();
        let waits = |step| {
            matches!(
                step,
                Step::Toc {
                    only_without_candidate: true,
                    ..
                }
            )
        };
        assert!(last.is_some_and(waits));
        // A release fits by the same limits, however it was found.
        let limits: Vec<_> = shipped.steps().map(Step::limits).collect();
        assert!(limits.iter().all(|of| *of == limits[0]));
    }

    #[test]
    fn step_that_is_off_is_not_given() {
        assert_eq!(names("[file_identifier]\non = false"), ["disc_id", "toc"]);
        assert_eq!(names("[disc_id]\non = false"), ["file_identifier", "toc"]);
        assert_eq!(names("[toc]\non = false"), ["file_identifier", "disc_id"]);
    }

    #[test]
    fn override_changes_only_what_it_names() {
        let changed = step(
            r#"
            [file_identifier]
            outcome = "attach"
            schemes = ["discogs:release"]
            fit.titles = 1
            "#,
        );
        let mut expected = step("");
        expected.outcome = Outcome::Attach;
        expected.schemes = vec!["discogs:release".to_owned()];
        expected.fit.titles = 1.0;
        assert_eq!(changed, expected);
    }

    #[test]
    fn override_of_what_is_not_there_is_an_error() {
        for (overrides, why) in [
            ("[name_search]", "no step `name_search`"),
            ("version = 2", "no step `version`"),
            ("file_identifier = true", "no step `file_identifier`"),
            ("[file_identifier]\nkind = \"x\"", "another step"),
            ("[file_identifier]\noff = true", "unknown field `off`"),
            (
                "[file_identifier]\nfit.title_share = 1",
                "unknown field `title_share`",
            ),
            ("[file_identifier]\nfit = 1", "invalid type"),
            (
                "[file_identifier]\noutcome = \"take\"",
                "unknown variant `take`",
            ),
            ("[file_identifier]\nmax_identifiers = -1", "invalid value"),
            ("[file_identifier]\nmax_identifiers = 0", "from 1 to 100"),
            ("[file_identifier]\nfit.min_files = 0", "from 1 to 1000"),
            ("[file_identifier]\nfit.titles = 0", "over 0"),
            ("[file_identifier]\nfit.album = 1.01", "1 at most"),
            ("[file_identifier]\nfit.artist = nan", "over 0"),
            ("[file_identifier]\nfit.names = 0", "`names` is from 1"),
            (
                "[file_identifier]\nfit.various_files = 0",
                "`various_files` is from 1",
            ),
            (
                "[file_identifier]\nfit.various_files = 4611686018427387904",
                "`various_files` is from 1",
            ),
            ("[file_identifier]\nfit.various_over = 1001", "1000 at most"),
            (
                "[file_identifier]\nfit.contained_title_over = 1001",
                "1000 at most",
            ),
            (
                "[file_identifier]\nfit.length_tolerance_ms = 60001",
                "60000 at most",
            ),
            ("[file_identifier]\nfit.without_note = 0", "over 0"),
            ("[file_identifier]\nfit.without_note = 1.1", "1 at most"),
            ("[file_identifier]\nfit.title = 1.1", "1 at most"),
            ("[file_identifier]\noutcome = { ask = [] }", "invalid type"),
            (
                "[file_identifier]\nfit = [3, 3000, 0.9, 0.8, 0.8, 0.8, 4, 0.97, 3, 2, 3]",
                "`fit` is a table",
            ),
            ("[disc_id]\nschemes = [\"a\"]", "unknown field `schemes`"),
            (
                "[disc_id]\nrepresentative = \"latest\"",
                "unknown variant `latest`",
            ),
            ("[disc_id]\nfit.titles = 0", "over 0"),
            ("[toc]\nfit.names = 0", "`names` is from 1"),
            ("[toc]\nowned = true", "unknown field `owned`"),
            ("[toc]\nonly_without_candidate = 1", "invalid type"),
            (
                "[disc_id]\nonly_without_candidate = true",
                "unknown field `only_without_candidate`",
            ),
            ("[disc_id]\nfit.names = 0", "`names` is from 1"),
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
            ("fit.min_files", 1_000),
            ("fit.names", 1_000),
            ("fit.various_files", 1_000),
            ("fit.various_over", 1_000),
            ("fit.contained_title_over", 1_000),
            ("fit.length_tolerance_ms", 60_000),
        ] {
            let set = |value: u32| effective(&format!("[file_identifier]\n{setting} = {value}"));
            set(1).unwrap();
            set(most).unwrap();
            set(most + 1).unwrap_err();
        }
    }

    #[test]
    fn policy_file_is_read_strictly() {
        let read = |policy: &str| Policy::read(policy, &Table::new());
        for (from, to, why) in [
            ("version = 5", "version = 0", "counts from 1"),
            ("version = 5", "", "missing field `version`"),
            (
                "version = 5",
                "version = 5\nname = \"x\"",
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
        let none = read(&format!("{head}step = []")).unwrap_err();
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
        assert_eq!((version, digest.len()), ("5", 40));
        // The same settings, however they are written.
        for same in [
            "[file_identifier]",
            "[file_identifier]\nfit.titles = 0.90\non = true",
            "file_identifier = { fit = { min_files = 3 } }",
        ] {
            assert_eq!(recorded(same), shipped, "{same}");
        }
        let mut seen = HashSet::from([shipped.clone()]);
        for (setting, value) in [
            ("on", "false"),
            ("outcome", "\"attach\""),
            ("schemes", "[\"discogs:release\", \"musicbrainz:release\"]"),
            ("schemes", "[\"musicbrainz:release\"]"),
            ("max_identifiers", "5"),
            ("fit.min_files", "4"),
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
        ] {
            let changed = recorded(&format!("[file_identifier]\n{setting} = {value}"));
            assert!(seen.insert(changed), "{setting} = {value}");
        }
        for change in ["on = false", "outcome = \"attach\"", "fit.titles = 0.91"] {
            for step in ["disc_id", "toc"] {
                let changed = recorded(&format!("[{step}]\n{change}"));
                assert!(seen.insert(changed), "{step}: {change}");
            }
        }
        // And with the shipped version, whatever it changed.
        let next = SHIPPED.replacen("version = 5", "version = 6", 1);
        let next = Policy::read(&next, &Table::new()).unwrap();
        assert!(next.recorded_version().starts_with("6-"));
        assert!(seen.insert(next.recorded_version()));
    }

    /// A new value for the same settings would make every album decided
    /// before look as if another policy had decided it.
    #[test]
    fn recorded_version_of_the_shipped_policy_is_known() {
        assert_eq!(
            shipped().recorded_version(),
            "5-b43107751983f10a8f8c8bd4a04622fd15b04733"
        );
    }
}
