//! What a role is called. Each source of credits has words of its own, and
//! says in a file how they are read and printed.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde::de::Error;

use super::super::{Qualifier, Role};

/// What is between a role and what is said of it.
const BETWEEN: &str = " – ";

/// The words of every source of credits.
#[derive(Debug, Default)]
pub struct Words {
    known: Vec<Vocabulary>,
    /// For a source without a file: its roles are printed as they are given.
    unknown: Vocabulary,
}

impl Words {
    /// Reads the TOML files that sources word their roles by. It is an
    /// error when one gives marks to a type, or when two of its roles are printed
    /// alike and do not have the same marks, as they are listed or with one mark
    /// more.
    pub fn read(files: &[&str]) -> Result<Self, toml::de::Error> {
        let known = files.iter().map(|file| {
            let read: Vocabulary = toml::from_str(file)?;
            read.check().map_err(toml::de::Error::custom)?;
            Ok(read)
        });
        Ok(Self {
            known: known.collect::<Result<_, _>>()?,
            unknown: Vocabulary::default(),
        })
    }

    /// The words of the source whose releases have this scheme.
    pub(super) fn of(&self, scheme: &str) -> &Vocabulary {
        let mut known = self.known.iter();
        let found = known.find(|of| of.schemes.iter().any(|known| known == scheme));
        found.unwrap_or(&self.unknown)
    }
}

/// How one source words its roles.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Vocabulary {
    /// The schemes of its releases.
    schemes: Vec<String>,
    /// Whether a role is a type, whose qualifiers are attributes with a
    /// meaning of their own. Otherwise it is text, whose qualifiers may say
    /// anything, and only [`Self::marks`] are read from them.
    typed: bool,
    /// By role, in lower case, or by type.
    roles: BTreeMap<String, Entry>,
    /// For text: the words that stand for each mark.
    marks: BTreeMap<Mark, Signs>,
    /// For text: words that keep their capital, in lower case.
    proper: Vec<String>,
    /// For types: the attributes that are marks.
    flags: BTreeMap<String, Mark>,
    /// For types: the attributes that stand for the text given with them.
    valued: Vec<String>,
    /// For types: other words for some attributes.
    attributes: BTreeMap<String, String>,
}

/// What a file says of a role.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Entry {
    /// What to print for it, if not the role itself.
    label: Option<String>,
    kind: Kind,
    /// Whether that is what somebody is called, such as "engineer", and not a
    /// thing, such as "photography".
    person: bool,
    /// For types: whether each attribute is a role of its own.
    each: bool,
    /// For text: the marks that it has in it, which the label leaves out: an "Assistant
    /// Engineer" is an engineer with a mark.
    marks: Marks,
    /// Its step in production and sound.
    rank: Option<Rank>,
    /// What it is instead in some classes.
    r#in: BTreeMap<String, Entry>,
}

/// How much a role says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    /// What somebody did.
    #[default]
    Task,
    /// Only that they took part.
    Presence,
    /// How they were billed.
    Billing,
}

/// The order of roles in production and sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Rank {
    Producer,
    /// Also an additional producer.
    CoProducer,
    Mixing,
    Engineer,
    Mastering,
    /// Any other work.
    Other,
    /// Additional, second and assistant work.
    Helping,
}

/// What a source says of somebody's part in a role, in the order printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mark {
    Second,
    Assistant,
    Associate,
    Co,
    Executive,
    Additional,
    Guest,
    Solo,
    Minor,
}

pub(super) type Marks = BTreeSet<Mark>;

impl Mark {
    /// Whether it may be in front of a role, such as "assistant" of what a
    /// person is called.
    fn goes_before(self, person: bool) -> bool {
        match self {
            Self::Additional | Self::Guest | Self::Solo => true,
            Self::Minor => false,
            _ => person,
        }
    }

    /// Whether whoever has it only assisted.
    pub(super) fn assists(self) -> bool {
        matches!(self, Self::Assistant | Self::Second)
    }

    fn word(self) -> &'static str {
        match self {
            Self::Second => "second",
            Self::Assistant => "assistant",
            Self::Associate => "associate",
            Self::Co => "co",
            Self::Executive => "executive",
            Self::Additional => "additional",
            Self::Guest => "guest",
            Self::Solo => "solo",
            Self::Minor => "minor part",
        }
    }
}

/// The words that stand for a mark in text.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Signs {
    /// Any of these.
    words: Vec<String>,
    /// Any word that starts with one of these.
    starts: Vec<String>,
    /// The first word of all, if it is one of these.
    first: Vec<String>,
    /// The classes where they mean something else, such as a second violin.
    not_in: Vec<String>,
}

/// What tells one role of a source from another: its text, or its type and
/// attributes.
pub(super) type Terms = Vec<String>;

/// A role in words.
#[derive(Debug)]
pub(super) struct Worded {
    /// As it is inside a phrase, such as "bass guitar".
    phrase: String,
    form: Form,
    person: bool,
    pub(super) kind: Kind,
    rank: Option<Rank>,
}

/// What may be done to a role's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// A mark may go in front.
    Phrase,
    /// It may only go after them.
    Closed,
    /// And they keep their case.
    Exact,
}

impl Vocabulary {
    /// Refuses a type with marks, which only its attributes give, and two
    /// roles that are printed alike and do not have the same marks. A label that
    /// is written like a role with several marks more is not found.
    fn check(&self) -> Result<(), String> {
        let within = self.roles.values().flat_map(|of| &of.r#in);
        let mut entries = self.roles.values().chain(within.clone().map(|(_, of)| of));
        if self.typed && entries.any(|of| !of.marks.is_empty()) {
            return Err("a type has marks, which only its attributes give".to_owned());
        }
        let classes: BTreeSet<&str> = within.map(|(class, _)| class.as_str()).collect();
        for class in classes.into_iter().chain([""]) {
            let mut printed: BTreeMap<String, Marks> = BTreeMap::new();
            for role in self.roles.keys() {
                let entry = self.entry(role, class);
                let own = entry.map(|of| of.marks.clone()).unwrap_or_default();
                let word = self.word(&vec![role.clone()], class);
                // As it is, and with each mark that a credit may add.
                let added = self.marks.keys().chain(self.flags.values());
                let added = added.map(|mark| own.iter().chain([mark]).copied().collect());
                for marks in added.chain([own.clone()]) {
                    let label = word.label(&marks);
                    let known = printed.entry(label.clone()).or_insert(marks.clone());
                    if *known != marks {
                        return Err(format!("{role:?} and another role are both {label:?}"));
                    }
                }
            }
        }
        Ok(())
    }

    /// The roles that a credit in `class` gives, and what it says of them.
    pub(super) fn read(&self, role: &Role, class: &str) -> (Vec<Terms>, Marks) {
        if !self.typed {
            let details = role.qualifiers.iter().map(|of| of.name.as_str());
            let mut marks = self.marks(details, class);
            let entry = self.entry(&role.name, class);
            marks.extend(entry.into_iter().flat_map(|of| &of.marks));
            return (vec![vec![role.name.clone()]], marks);
        }
        let mut marks = Marks::new();
        let mut attributes = BTreeSet::new();
        for Qualifier { name, value } in &role.qualifiers {
            if self.valued.contains(name) {
                attributes.extend(value.clone());
            } else if let Some(mark) = self.flags.get(name) {
                marks.insert(*mark);
            } else {
                attributes.insert(name.clone());
            }
        }
        let kind = || role.name.clone();
        let each = self.entry(&role.name, class).is_some_and(|of| of.each);
        let terms = if each && !attributes.is_empty() {
            attributes.into_iter().map(|of| vec![kind(), of]).collect()
        } else {
            vec![[kind()].into_iter().chain(attributes).collect()]
        };
        (terms, marks)
    }

    /// A role in words, in this class.
    pub(super) fn word(&self, terms: &Terms, class: &str) -> Worded {
        let (role, attributes) = terms
            .split_first()
            .map_or(("", &[][..]), |(role, rest)| (role.as_str(), rest));
        let entry = self.entry(role, class);
        let label = entry.and_then(|of| of.label.as_deref());
        let mut worded = Worded {
            phrase: label.unwrap_or(role).to_owned(),
            form: Form::Phrase,
            person: entry.is_some_and(|of| of.person),
            kind: entry.map(|of| of.kind).unwrap_or_default(),
            rank: entry.and_then(|of| of.rank),
        };
        if !self.typed {
            if let Some(label) = label {
                let (first, rest) = label.split_at(label.find(' ').unwrap_or(label.len()));
                worded.phrase = self.lowered(first) + rest;
            } else if is_plain(role) {
                let words: Vec<_> = role.split(' ').map(|word| self.lowered(word)).collect();
                worded.phrase = words.join(" ");
            } else {
                worded.form = Form::Exact;
            }
        } else if !attributes.is_empty() {
            let mut named: Vec<&str> = attributes
                .iter()
                .map(|of| self.attributes.get(of).unwrap_or(of).as_str())
                .collect();
            named.sort_unstable();
            let named = named.join(", ");
            (worded.kind, worded.person) = (Kind::Task, false);
            if entry.is_some_and(|of| of.each) {
                worded.phrase = named;
            } else {
                worded.phrase = [&worded.phrase, BETWEEN, &named].concat();
                worded.form = Form::Closed;
            }
        }
        worded
    }

    fn entry(&self, role: &str, class: &str) -> Option<&Entry> {
        let entry = if self.typed {
            self.roles.get(role)
        } else {
            self.roles.get(&role.to_ascii_lowercase())
        }?;
        Some(entry.r#in.get(class).unwrap_or(entry))
    }

    /// The marks that a text gives in this class.
    fn marks<'a>(&self, text: impl Iterator<Item = &'a str>, class: &str) -> Marks {
        let text: Vec<String> = text.map(str::to_ascii_lowercase).collect();
        let words = text
            .iter()
            .flat_map(|text| text.split(|c: char| !c.is_ascii_alphanumeric()));
        let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
        let is = |known: &[String], word: &str| known.iter().any(|known| known == word);
        let given = |signs: &&Signs| {
            !is(&signs.not_in, class)
                && (words.first().is_some_and(|word| is(&signs.first, word))
                    || words.iter().any(|word| {
                        is(&signs.words, word) || signs.starts.iter().any(|of| word.starts_with(of))
                    }))
        };
        let marks = self.marks.iter().filter(|(_, signs)| given(signs));
        marks.map(|(mark, _)| *mark).collect()
    }

    /// A word as it is inside a phrase: without its capital, unless it is a
    /// name or not a plain word.
    fn lowered(&self, word: &str) -> String {
        let is_capital = |part: &str| part.len() == 1 && starts_with_capital(part);
        if self.proper.contains(&word.to_ascii_lowercase()) || word.split('-').any(is_capital) {
            return word.to_owned();
        }
        let is_small = |c: char| c.is_ascii_lowercase() || matches!(c, '\'' | '’');
        let parts = word.split('-').map(|part| {
            if part.chars().skip(1).all(is_small) {
                part.to_ascii_lowercase()
            } else {
                part.to_owned()
            }
        });
        parts.collect::<Vec<_>>().join("-")
    }
}

impl Worded {
    /// The role with what is said of it, such as "Assistant engineer" or
    /// "Engineer – assistant, additional". A "Studio assistant" says it already.
    pub(super) fn label(&self, marks: &Marks) -> String {
        let words = self.phrase.split(' ');
        let is_new = |mark: &&Mark| !words.clone().any(|of| of.eq_ignore_ascii_case(mark.word()));
        let marks: Vec<&Mark> = marks.iter().filter(is_new).collect();
        if let ([mark], Form::Phrase) = (&marks[..], self.form)
            && mark.goes_before(self.person)
        {
            let joint = if **mark == Mark::Co { "-" } else { " " };
            return capitalised(&[mark.word(), joint, &self.phrase].concat());
        }
        let label = match self.form {
            Form::Exact => self.phrase.clone(),
            Form::Phrase | Form::Closed => capitalised(&self.phrase),
        };
        if marks.is_empty() {
            return label;
        }
        let marks: Vec<_> = marks.iter().map(|mark| mark.word()).collect();
        [&label, BETWEEN, &marks.join(", ")].concat()
    }

    /// Where the role goes in production and sound.
    pub(super) fn rank(&self, marks: &Marks) -> Rank {
        let mut said = marks.iter();
        match (self.rank, said.next(), said.next()) {
            (Some(rank), None, _) => return rank,
            (Some(Rank::Producer), Some(Mark::Co | Mark::Additional), None) => {
                return Rank::CoProducer;
            }
            _ => {}
        }
        let helping =
            |mark: &Mark| matches!(mark, Mark::Second | Mark::Assistant | Mark::Additional);
        if marks.iter().any(helping) {
            Rank::Helping
        } else {
            Rank::Other
        }
    }
}

fn starts_with_capital(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_uppercase())
}

/// A text with a first capital, unless its first word has one somewhere, as
/// "iPad" has.
fn capitalised(text: &str) -> String {
    let first = text.split(' ').next().unwrap_or_default();
    let mut text = text.to_owned();
    if !first.contains(|c: char| c.is_ascii_uppercase())
        && let Some(start) = text.get_mut(..1)
    {
        start.make_ascii_uppercase();
    }
    text
}

/// Whether text that no file lists reads well in sentence case: a few words
/// without signs, and no sentence about somebody, such as "Mixed By".
fn is_plain(text: &str) -> bool {
    let is_sign = |c: char| c.is_control() || "/\\()[]{}:;,\"*_|<>=+`".contains(c);
    let last = text.rsplit(' ').next().unwrap_or_default();
    let last = last.to_ascii_lowercase();
    text.split(' ').count() <= 5
        && text.split(' ').all(|word| !word.is_empty())
        && !text.contains(is_sign)
        && last.rsplit('-').next() != Some("by")
        && !last.ends_with("ed")
}
