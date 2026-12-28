//! The order that pictures are looked for in, as data.

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use serde::Deserialize;
use toml::{Table, Value};

use super::{ArtworkRole, KeyKind};
use crate::identify::PolicyError;

/// The policy of each role as shipped.
fn shipped(role: ArtworkRole) -> &'static str {
    match role {
        ArtworkRole::Cover => include_str!("covers.toml"),
        ArtworkRole::Portrait => include_str!("portraits.toml"),
        ArtworkRole::Header => include_str!("headers.toml"),
        ArtworkRole::Person => include_str!("people.toml"),
    }
}

const DAY_MS: i64 = 86_400_000;

/// Where pictures of one role are looked for, in order. `covers.toml` and
/// `portraits.toml` beside this file say what each setting is for. There is none
/// that [`ArtworkPolicy::effective`] did not check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkPolicy {
    role: ArtworkRole,
    settings: Settings,
    dormant: BTreeSet<String>,
}

/// One rule of a [`ArtworkPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule<'a> {
    /// The key of the source.
    pub source: &'a str,
    /// What it is asked by.
    pub kind: KeyKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    not_there_days: u32,
    #[serde(default)]
    larger_first: Vec<String>,
    #[serde(rename = "rule")]
    rules: Vec<RuleSettings>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSettings {
    source: String,
    key: KeyKind,
    on: bool,
    /// Whether the source may be asked by this key of a match that is only suggested,
    /// where the listener lets covers be looked for by those.
    #[serde(default)]
    by_suggestion: bool,
    /// Whether it has the fronts of a release in an order of its own, so that a square one
    /// among the first is preferred to one that is not.
    #[serde(default)]
    several_fronts: bool,
}

/// The rules for covers as shipped. What a source can do is no setting of the listener's.
static COVERS: LazyLock<Vec<RuleSettings>> = LazyLock::new(|| {
    let covers = Settings::read(shipped(ArtworkRole::Cover), &Table::new());
    covers.map(|(covers, _)| covers.rules).unwrap_or_default()
});

fn cover_rule(source: &str, kind: KeyKind) -> Option<&'static RuleSettings> {
    let mut rules = COVERS.iter();
    rules.find(|rule| (rule.source.as_str(), rule.key) == (source, kind))
}

/// Whether this source may be asked for a cover by this key of a match that is only
/// suggested. Another that takes the same kind of ID may not for that.
pub fn takes_suggestion(source: &str, kind: KeyKind) -> bool {
    cover_rule(source, kind).is_some_and(|rule| rule.by_suggestion)
}

/// Whether this source has several fronts by this key, of which one may be better cut.
pub(super) fn has_several_fronts(source: &str, kind: KeyKind) -> bool {
    cover_rule(source, kind).is_some_and(|rule| rule.several_fronts)
}

impl RuleSettings {
    /// What it goes by, such as `itunes.names`.
    fn name(&self) -> String {
        format!("{}.{}", self.source, self.key.name())
    }
}

impl ArtworkPolicy {
    /// The policy as shipped.
    pub fn shipped(role: ArtworkRole) -> Result<Self, PolicyError> {
        Self::effective(role, &Table::new())
    }

    /// The policy in force: the shipped one with `overrides` laid over it.
    ///
    /// Overrides outlive the rules that they were written for. A rule that `order` does not
    /// name comes after those that it does, as shipped, and what names a rule that there is
    /// none of changes nothing and is [dormant](Self::dormant).
    ///
    /// ```toml
    /// not_there_days = 7
    /// order = [
    ///     "itunes.barcode",
    ///     "itunes.names",
    ///     "discogs.linked_release",
    ///     "coverartarchive.release",
    ///     "coverartarchive.release_group",
    /// ]
    /// coverartarchive.release_group.on = false
    /// ```
    pub fn effective(role: ArtworkRole, overrides: &Table) -> Result<Self, PolicyError> {
        let (settings, dormant) = Settings::read(shipped(role), overrides)?;
        Ok(Self {
            role,
            settings,
            dormant,
        })
    }

    /// The rules that the overrides name and this version does not have.
    pub fn dormant(&self) -> impl Iterator<Item = &str> {
        self.dormant.iter().map(String::as_str)
    }

    /// What the pictures are for.
    pub(crate) fn role(&self) -> ArtworkRole {
        self.role
    }

    /// The rules that are on, in the order to try them.
    pub fn rules(&self) -> impl Iterator<Item = Rule<'_>> {
        let on = self.settings.rules.iter().filter(|rule| rule.on);
        on.map(|rule| Rule {
            source: &rule.source,
            kind: rule.key,
        })
    }

    /// The same, each with its rank. Those next to each other that are to be tried
    /// together share one.
    pub(super) fn ranked_rules(&self) -> impl Iterator<Item = (usize, Rule<'_>)> {
        let is_shared = |rule: &Rule<'_>| {
            let name = format!("{}.{}", rule.source, rule.kind.name());
            self.settings.larger_first.contains(&name)
        };
        let mut last = (0, false);
        self.rules().map(move |rule| {
            let is_shared = is_shared(&rule);
            let rank = last.0 + usize::from(!(last.1 && is_shared));
            last = (rank, is_shared);
            (rank, rule)
        })
    }

    /// Whether word of `at_ms` that a source has nothing is too old by now.
    pub fn is_outdated(&self, at_ms: i64, now_ms: i64) -> bool {
        self.outdated_at(at_ms) <= now_ms
    }

    /// When it is.
    pub fn outdated_at(&self, at_ms: i64) -> i64 {
        at_ms.saturating_add(i64::from(self.settings.not_there_days) * DAY_MS)
    }
}

impl Settings {
    fn read(policy: &str, overrides: &Table) -> Result<(Self, BTreeSet<String>), PolicyError> {
        let mut policy: Settings = toml::from_str(policy).map_err(PolicyError::unreadable)?;
        policy.check()?;
        let mut dormant = BTreeSet::new();
        for (name, change) in overrides {
            match name.as_str() {
                "not_there_days" => {
                    let days = change.as_integer().and_then(|days| days.try_into().ok());
                    // 0 is refused below, as is any number that is too large.
                    policy.not_there_days = days.unwrap_or(0);
                }
                "order" => {
                    let order = names_in(name, change)?;
                    let place = |rule: &RuleSettings| {
                        let named = order.iter().position(|of| *of == rule.name());
                        named.unwrap_or(order.len())
                    };
                    policy.rules.sort_by_key(place);
                    dormant.extend(order);
                }
                "larger_first" => {
                    policy.larger_first = names_in(name, change)?;
                    dormant.extend(policy.larger_first.iter().cloned());
                }
                source => dormant.extend(policy.change(source, change)?),
            }
        }
        dormant.retain(|name| !policy.rules.iter().any(|rule| rule.name() == *name));
        policy.larger_first.retain(|name| !dormant.contains(name));
        policy.check()?;
        Ok((policy, dormant))
    }

    /// Changes the rules of one source, each by what it is asked by, and gives back their
    /// names.
    fn change(&mut self, source: &str, changes: &Value) -> Result<Vec<String>, PolicyError> {
        let Value::Table(changes) = changes else {
            return Err(PolicyError(format!("there is no setting `{source}`")));
        };
        let mut names = Vec::new();
        for (key, changes) in changes {
            let name = format!("{source}.{key}");
            if KeyKind::from_name(key).is_none() {
                return Err(PolicyError(format!("`{name}` names no rule")));
            }
            let changes = changes.as_table().filter(|of| of.len() == 1);
            let Some(Value::Boolean(on)) = changes.and_then(|of| of.get("on")) else {
                let why = format!("`{name}` takes `on` alone, which is true or false");
                return Err(PolicyError(why));
            };
            if let Some(rule) = self.rules.iter_mut().find(|rule| rule.name() == name) {
                rule.on = *on;
            }
            names.push(name);
        }
        Ok(names)
    }

    /// What strict reading alone does not see.
    fn check(&self) -> Result<(), PolicyError> {
        let refused = |what: &str| Err(PolicyError(what.to_owned()));
        if !(1..=3_650).contains(&self.not_there_days) {
            return refused("`not_there_days` is a whole number from 1 to 3650");
        }
        let mut names = HashSet::new();
        if !self.rules.iter().all(|rule| names.insert(rule.name())) {
            return refused("there are two rules of one name");
        }
        Ok(())
    }
}

/// The rules that a list names, each once. One is a source and what it is asked by, whether
/// this version has it or not.
fn names_in(setting: &str, list: &Value) -> Result<Vec<String>, PolicyError> {
    let names: Option<Vec<String>> = list.clone().try_into().ok();
    let mut seen = HashSet::new();
    let is_rule = |name: &String| {
        let parts = name.split_once('.');
        parts.is_some_and(|(source, key)| !source.is_empty() && KeyKind::from_name(key).is_some())
    };
    let names = names.filter(|of| {
        of.iter()
            .all(|name| is_rule(name) && seen.insert(name.clone()))
    });
    names.ok_or_else(|| PolicyError(format!("`{setting}` lists rules, each once")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORDER: [&str; 5] = [
        "coverartarchive.release",
        "coverartarchive.release_group",
        "itunes.barcode",
        "itunes.names",
        "discogs.linked_release",
    ];

    fn effective(overrides: &str) -> Result<ArtworkPolicy, PolicyError> {
        ArtworkPolicy::effective(ArtworkRole::Cover, &overrides.parse().unwrap())
    }

    fn names(policy: &ArtworkPolicy) -> Vec<String> {
        let rules = policy.rules();
        rules
            .map(|rule| format!("{}.{}", rule.source, rule.kind.name()))
            .collect()
    }

    #[test]
    fn artists_are_looked_for_by_ids_alone() {
        let rules = |role| names(&ArtworkPolicy::shipped(role).unwrap());
        let headers = ["fanarttv.artist", "theaudiodb.artist", "wikimedia.wikidata"];
        assert_eq!(rules(ArtworkRole::Header), headers);
        let portraits = [&headers[..], &["discogs.linked_artist"]].concat();
        assert_eq!(rules(ArtworkRole::Portrait), portraits);
        let people = [
            "wikimedia.wikidata",
            "discogs.linked_artist",
            "theaudiodb.artist",
        ];
        assert_eq!(rules(ArtworkRole::Person), people);
    }

    #[test]
    fn larger_picture_goes_first_only_between_neighbours() {
        let ranks = |overrides: &str| -> Vec<usize> {
            let overrides = overrides.parse().unwrap();
            let policy = ArtworkPolicy::effective(ArtworkRole::Portrait, &overrides).unwrap();
            policy.ranked_rules().map(|(rank, _)| rank).collect()
        };
        assert_eq!(ranks(""), [1, 1, 2, 3]);
        assert_eq!(ranks("larger_first = []"), [1, 2, 3, 4]);
        let apart = r#"order = ["fanarttv.artist", "wikimedia.wikidata", "theaudiodb.artist",
            "discogs.linked_artist"]"#;
        assert_eq!(ranks(apart), [1, 2, 3, 4]);
        assert_eq!(ranks("larger_first = [\"itunes.names\"]"), [1, 2, 3, 4]);
        let wrong = "larger_first = 1".parse().unwrap();
        ArtworkPolicy::effective(ArtworkRole::Portrait, &wrong).unwrap_err();
    }

    /// Nor does a source inherit it that is asked by the same IDs.
    #[test]
    fn only_the_archive_takes_a_suggestion() {
        for name in ORDER {
            let (source, kind) = name.split_once('.').unwrap();
            let kind = KeyKind::from_name(kind).unwrap();
            let is_archive = source == "coverartarchive";
            assert_eq!(takes_suggestion(source, kind), is_archive, "{name}");
            assert_eq!(has_several_fronts(source, kind), is_archive, "{name}");
            assert!(!takes_suggestion("cedar", kind) && !has_several_fronts("cedar", kind));
        }
    }

    #[test]
    fn rule_that_is_off_is_not_given() {
        for off in ORDER {
            let policy = effective(&format!("{off}.on = false")).unwrap();
            let mut left = ORDER.to_vec();
            left.retain(|name| *name != off);
            assert_eq!(names(&policy), left);
        }
        assert_eq!(
            effective("itunes.names.on = true"),
            Ok(ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap())
        );
    }

    #[test]
    fn rules_can_be_put_in_another_order() {
        let mut turned = ORDER;
        turned.reverse();
        let order = |of: &[&str]| format!("order = {of:?}");
        assert_eq!(names(&effective(&order(&turned)).unwrap()), turned);
        // Each keeps its own setting, wherever it is.
        let off = format!("{}\nitunes.names.on = false", order(&turned));
        let left = [turned[0], turned[2], turned[3], turned[4]];
        assert_eq!(names(&effective(&off).unwrap()), left);
        let twice = [ORDER[0], ORDER[1], ORDER[0]];
        let wrong = [&twice[..], &["itunes"], &[".names"], &["itunes.title"]];
        let wrong = wrong.map(order).into_iter();
        let forms = ["order = 1", "order = \"itunes.names\"", "order = [1]"];
        for wrong in wrong.chain(forms.map(str::to_owned)) {
            let error = effective(&wrong).unwrap_err().to_string();
            assert_eq!(error, "`order` lists rules, each once", "{wrong}");
        }
    }

    /// As when an upgrade brings a rule that the listener's order was written before.
    #[test]
    fn rule_that_an_order_does_not_name_comes_after_it() {
        let policy = effective("order = [\"discogs.linked_release\", \"itunes.names\"]").unwrap();
        let expected = [ORDER[4], ORDER[3], ORDER[0], ORDER[1], ORDER[2]];
        assert_eq!(names(&policy), expected);
        assert_eq!(policy.dormant().count(), 0);
        assert_eq!(names(&effective("order = []").unwrap()), ORDER);
    }

    /// As when a source was removed that the listener's settings name.
    #[test]
    fn override_of_a_rule_that_is_gone_is_dormant() {
        let policy = effective(
            "order = [\"shop.names\", \"itunes.names\", \"itunes.release\"]
             larger_first = [\"shop.barcode\", \"itunes.names\"]
             shop.names.on = false",
        );
        let policy = policy.unwrap();
        assert_eq!(names(&policy)[0], "itunes.names");
        assert_eq!(names(&policy).len(), ORDER.len());
        let dormant: Vec<_> = policy.dormant().collect();
        assert_eq!(dormant, ["itunes.release", "shop.barcode", "shop.names"]);
    }

    #[test]
    fn override_of_what_is_not_there_is_an_error() {
        for (overrides, why) in [
            ("version = 2", "no setting `version`"),
            ("itunes = false", "no setting `itunes`"),
            ("[[rule]]\non = false", "no setting `rule`"),
            ("itunes.on = false", "`itunes.on` names no rule"),
            ("shop.name.on = false", "`shop.name` names no rule"),
            ("shop.names.on = 0", "`shop.names` takes `on` alone"),
            ("itunes.names = false", "`itunes.names` takes `on` alone"),
            ("itunes.names = [false]", "`itunes.names` takes `on` alone"),
            ("itunes.names.on = 0", "`itunes.names` takes `on` alone"),
            ("itunes.names.off = true", "`itunes.names` takes `on` alone"),
            (
                "itunes.names = { on = true, source = \"shop\" }",
                "`itunes.names` takes `on` alone",
            ),
            ("not_there_days = 0", "from 1 to 3650"),
            ("not_there_days = -1", "from 1 to 3650"),
            ("not_there_days = 3651", "from 1 to 3650"),
            ("not_there_days = 4294967297", "from 1 to 3650"),
            ("not_there_days = 1.5", "from 1 to 3650"),
            ("not_there_days = \"7\"", "from 1 to 3650"),
        ] {
            let error = effective(overrides).unwrap_err().to_string();
            assert!(error.contains(why), "{overrides}: {error}");
        }
        for days in [1, 3_650] {
            effective(&format!("not_there_days = {days}")).unwrap();
        }
    }

    #[test]
    fn policy_file_is_read_strictly() {
        for (from, to, why) in [
            ("not_there_days = 30", "", "missing field `not_there_days`"),
            ("not_there_days = 30", "days = 30", "unknown field `days`"),
            ("on = true", "", "missing field `on`"),
            ("on = true", "on = true\nrank = 1", "unknown field `rank`"),
            ("\"names\"", "\"title\"", "unknown variant `title`"),
            ("\"names\"", "\"barcode\"", "two rules of one name"),
        ] {
            let covers = shipped(ArtworkRole::Cover);
            assert!(covers.contains(from));
            let changed = covers.replacen(from, to, 1);
            let error = Settings::read(&changed, &Table::new()).unwrap_err();
            assert!(error.to_string().contains(why), "{to}: {error}");
        }
    }
}
