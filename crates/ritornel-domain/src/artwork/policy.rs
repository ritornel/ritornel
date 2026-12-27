//! The order that pictures are looked for in, as data.

use std::collections::HashSet;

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
        let settings = Settings::read(shipped(role), overrides)?;
        Ok(Self { role, settings })
    }

    /// What the pictures are for.
    pub(super) fn role(&self) -> ArtworkRole {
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
    fn read(policy: &str, overrides: &Table) -> Result<Self, PolicyError> {
        let mut policy: Settings = toml::from_str(policy).map_err(PolicyError::unreadable)?;
        for (name, change) in overrides {
            match name.as_str() {
                "not_there_days" => {
                    let days = change.as_integer().and_then(|days| days.try_into().ok());
                    // 0 is refused below, as is any number that is too large.
                    policy.not_there_days = days.unwrap_or(0);
                }
                "order" => policy.put_in_order(change)?,
                "larger_first" => {
                    let names = change.clone().try_into();
                    policy.larger_first = names.map_err(PolicyError::unreadable)?;
                }
                source => policy.change(source, change)?,
            }
        }
        policy.check()?;
        Ok(policy)
    }

    /// Changes the rules of one source, each by what it is asked by.
    fn change(&mut self, source: &str, changes: &Value) -> Result<(), PolicyError> {
        let Value::Table(changes) = changes else {
            return Err(PolicyError(format!("there is no setting `{source}`")));
        };
        if !self.rules.iter().any(|rule| rule.source == source) {
            return Err(PolicyError(format!("there is no source `{source}`")));
        }
        for (key, changes) in changes {
            let name = format!("{source}.{key}");
            let Some(rule) = self.rules.iter_mut().find(|rule| rule.name() == name) else {
                return Err(PolicyError(format!("there is no rule `{name}` to change")));
            };
            let changes = changes.as_table().filter(|of| of.len() == 1);
            let Some(Value::Boolean(on)) = changes.and_then(|of| of.get("on")) else {
                let why = format!("`{name}` takes `on` alone, which is true or false");
                return Err(PolicyError(why));
            };
            rule.on = *on;
        }
        Ok(())
    }

    /// Puts the rules in the order that names them.
    fn put_in_order(&mut self, order: &Value) -> Result<(), PolicyError> {
        let order = order.as_array().map(Vec::as_slice).unwrap_or_default();
        let place = |rule: &RuleSettings| {
            let name = rule.name();
            order.iter().position(|of| of.as_str() == Some(&name))
        };
        if order.len() != self.rules.len() || self.rules.iter().any(|rule| place(rule).is_none()) {
            return Err(PolicyError("`order` names each rule once".to_owned()));
        }
        self.rules.sort_by_key(place);
        Ok(())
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
        if !self.larger_first.iter().all(|name| names.contains(name)) {
            return refused("`larger_first` names rules that there are");
        }
        Ok(())
    }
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
    fn shipped_policy_goes_from_the_release_to_its_link() {
        let shipped = ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap();
        assert_eq!(names(&shipped), ORDER);
        assert_eq!(shipped.settings.not_there_days, 30);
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
        for wrong in ["larger_first = [\"itunes.names\"]", "larger_first = 1"] {
            let wrong = wrong.parse().unwrap();
            ArtworkPolicy::effective(ArtworkRole::Portrait, &wrong).unwrap_err();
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
        let twice = [ORDER[0], ORDER[1], ORDER[2], ORDER[3], ORDER[3]];
        let unknown = [ORDER[0], ORDER[1], ORDER[2], ORDER[3], "itunes.release"];
        let longer = [&ORDER[..], &ORDER[..1]].concat();
        let wrong = [&[][..], &ORDER[..4], &twice, &unknown, &longer];
        let wrong = wrong.map(order).into_iter();
        let forms = ["order = 1", "order = \"itunes.names\"", "order = [1]"];
        for wrong in wrong.chain(forms.map(str::to_owned)) {
            let error = effective(&wrong).unwrap_err().to_string();
            assert_eq!(error, "`order` names each rule once", "{wrong}");
        }
    }

    #[test]
    fn override_of_what_is_not_there_is_an_error() {
        for (overrides, why) in [
            ("version = 2", "no setting `version`"),
            ("itunes = false", "no setting `itunes`"),
            ("[[rule]]\non = false", "no setting `rule`"),
            ("[shop]", "no source `shop`"),
            ("typo = {}", "no source `typo`"),
            ("shop.names.on = false", "no source `shop`"),
            ("itunes.release.on = false", "no rule `itunes.release`"),
            ("itunes.on = false", "no rule `itunes.on`"),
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
