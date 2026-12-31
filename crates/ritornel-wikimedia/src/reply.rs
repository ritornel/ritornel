//! Reads the replies of Wikidata and of Wikimedia Commons. It uses no network and
//! no clock.

use ritornel_source::{Error, PictureCredit, Reply, SubjectKind, author_name, commons_credit};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::credit::plain_text;
use crate::{COPY_WIDTH, is_file_name};

/// A picture on Wikimedia Commons, and which of its copies to download.
pub(crate) struct CommonsFile {
    /// Its name there, with `File:` before it.
    pub(crate) title: String,
    /// How wide and high it is as it was uploaded.
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) address: String,
    /// How wide and high the picture at the address is.
    pub(crate) size: (u32, u32),
    pub(crate) credit: PictureCredit,
}

/// Both services answer with status 200 and one of these when they fail.
#[derive(Deserialize)]
struct Failure {
    code: String,
}

#[derive(Deserialize)]
struct Claims {
    error: Option<Failure>,
    /// By property, and an empty list instead when there are none.
    claims: Option<Value>,
}

#[derive(Deserialize)]
struct Statement {
    rank: String,
    mainsnak: Snak,
}

#[derive(Deserialize)]
struct Snak {
    /// `value`, or that there is none or that it is not known.
    snaktype: String,
    datavalue: Option<DataValue>,
}

#[derive(Deserialize)]
struct DataValue {
    value: Value,
}

/// Wikidata class Q-ID for a human being.
const HUMAN_CLASS: &str = "Q5";

/// Canonical Wikidata `P31` (instance of) classes for musical groups, ensembles,
/// and organizations. Any of these without [`HUMAN_CLASS`] classifies an item as
/// [`SubjectKind::Group`].
const GROUP_CLASSES: &[&str] = &[
    "Q215380",   // musical group
    "Q2088357",  // musical ensemble
    "Q5741069",  // rock band
    "Q56816954", // heavy metal band
    "Q9212979",  // musical duo
    "Q281643",   // musical trio
    "Q216337",   // boy band
    "Q641066",   // girl group
    "Q42998",    // orchestra
    "Q239582",   // symphony orchestra
    "Q131186",   // choir
    "Q32178211", // music organization
    "Q43229",    // organization
    "Q18127",    // record label
    "Q4830453",  // business
    "Q783794",   // company
];

/// Reads the statements of `property` from a `wbgetclaims` reply. `None` when
/// Wikidata answered `no-such-entity`.
fn read_statements(reply: &Reply, property: &str) -> Result<Option<Vec<Statement>>, Error> {
    const NAME: &str = "Wikidata";
    let answer: Claims = parse(NAME, reply)?;
    if let Some(failure) = answer.error {
        return match failure.code.as_str() {
            "no-such-entity" => Ok(None),
            _ => Err(failed(NAME)),
        };
    }
    let claims = match answer.claims {
        Some(Value::Object(mut claims)) => claims.remove(property),
        Some(Value::Array(none)) if none.is_empty() => None,
        _ => return Err(unexpected(NAME, "no claims")),
    };
    let Some(claims) = claims else {
        return Ok(Some(Vec::new()));
    };
    let statements = Vec::<Statement>::deserialize(claims)
        .map_err(|_| unexpected(NAME, "a claim that is none"))?;
    Ok(Some(statements))
}

/// Reads the names of an item's pictures (P18): those that Wikidata prefers, or
/// else those of the normal rank, and never one that it has as wrong. What can be
/// the name of no file is passed over before that. `None` when Wikidata answered
/// `no-such-entity`.
pub(crate) fn read_file_names(reply: &Reply) -> Result<Option<Vec<String>>, Error> {
    let Some(statements) = read_statements(reply, "P18")? else {
        return Ok(None);
    };
    let of_rank = |rank: &str| -> Vec<String> {
        let statements = statements.iter().filter(|of| of.rank == rank);
        let names = statements.filter_map(|of| of.mainsnak.text());
        let names = names.filter(|name| is_file_name(name));
        names.map(str::to_owned).collect()
    };
    let preferred = of_rank("preferred");
    if preferred.is_empty() {
        return Ok(Some(of_rank("normal")));
    }
    Ok(Some(preferred))
}

/// Classifies an item from its `P31` (instance of) claims: [`SubjectKind::Person`]
/// when human (`Q5`) without a group/organization class, [`SubjectKind::Group`]
/// when a group/organization class without `Q5`, and [`SubjectKind::Unknown`] when
/// absent or ambiguous.
pub(crate) fn read_subject_kind(reply: &Reply) -> Result<SubjectKind, Error> {
    let Some(statements) = read_statements(reply, "P31")? else {
        return Ok(SubjectKind::Unknown);
    };
    let of_rank = |rank: &str| -> Vec<&str> {
        statements
            .iter()
            .filter(|of| of.rank == rank)
            .filter_map(|of| of.mainsnak.item_id())
            .collect()
    };
    let preferred = of_rank("preferred");
    let ids = if preferred.is_empty() {
        of_rank("normal")
    } else {
        preferred
    };
    let has_human = ids.contains(&HUMAN_CLASS);
    let has_group = ids.iter().any(|id| GROUP_CLASSES.contains(id));
    Ok(match (has_human, has_group) {
        (true, false) => SubjectKind::Person,
        (false, true) => SubjectKind::Group,
        _ => SubjectKind::Unknown,
    })
}

impl Snak {
    fn text(&self) -> Option<&str> {
        let value = self.datavalue.as_ref().filter(|_| self.snaktype == "value");
        value?.value.as_str()
    }

    fn item_id(&self) -> Option<&str> {
        let value = self.datavalue.as_ref().filter(|_| self.snaktype == "value");
        value?.value.get("id")?.as_str()
    }
}

#[derive(Deserialize)]
struct Pages {
    error: Option<Failure>,
    query: Option<Query>,
}

#[derive(Deserialize)]
struct Query {
    pages: Vec<Page>,
}

#[derive(Deserialize)]
struct Page {
    title: String,
    /// Left out where there is no such file.
    #[serde(default)]
    imageinfo: Vec<ImageInfo>,
}

#[derive(Deserialize)]
struct ImageInfo {
    /// As it was uploaded.
    width: u32,
    height: u32,
    url: String,
    /// The copy of the width that was asked for. For a smaller file it is the file
    /// itself, with the size that it would have.
    thumburl: Option<String>,
    thumbwidth: Option<u32>,
    thumbheight: Option<u32>,
    descriptionurl: String,
    mime: String,
    /// What the file's page says about it. It may be of any shape.
    #[serde(default)]
    extmetadata: Value,
}

/// Reads what Commons has about one file. `None` if there is no such file, or if it
/// is no JPEG or PNG: nothing else can be read once it is downloaded.
pub(crate) fn read_file(reply: &Reply) -> Result<Option<CommonsFile>, Error> {
    const NAME: &str = "Wikimedia Commons";
    let answer: Pages = parse(NAME, reply)?;
    if answer.error.is_some() {
        return Err(failed(NAME));
    }
    let query = answer.query.ok_or_else(|| unexpected(NAME, "no query"))?;
    let file = query.pages.into_iter().find_map(|page| {
        let info = page.imageinfo.into_iter().next()?;
        Some((page.title, info))
    });
    let file = file.filter(|(_, info)| matches!(info.mime.as_str(), "image/jpeg" | "image/png"));
    Ok(file.map(|(title, info)| info.read(title)))
}

impl ImageInfo {
    fn read(self, title: String) -> CommonsFile {
        let said = |name: &str| {
            let said = self.extmetadata.get(name).and_then(|of| of.get("value"));
            plain_text(said.and_then(Value::as_str).unwrap_or_default())
        };
        let credit = PictureCredit {
            line: commons_credit(&author_name(&said("Artist")), &said("LicenseShortName")),
            link: Some(self.descriptionurl).filter(|url| !url.is_empty()),
        };
        let copy = self.thumburl.zip(self.thumbwidth.zip(self.thumbheight));
        let (address, size) = copy
            .filter(|_| self.width > COPY_WIDTH)
            .unwrap_or((self.url, (self.width, self.height)));
        CommonsFile {
            title,
            width: self.width,
            height: self.height,
            address,
            size,
            credit,
        }
    }
}

/// Neither service has a status of its own for what it does not have, so one other
/// than 200 is a failure.
fn parse<T: DeserializeOwned>(name: &str, reply: &Reply) -> Result<T, Error> {
    if reply.status != 200 {
        return Err(Error::source(format!("{name} failed ({})", reply.status)));
    }
    // Only where it went wrong: serde's own message quotes the reply.
    serde_json::from_str(&reply.body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(name, &format!("line {line}, column {column}"))
    })
}

/// It says why in its own words, which are not repeated. It may be busy, so it is
/// worth asking again.
fn failed(name: &str) -> Error {
    Error::source(format!("{name} could not answer: ask again later"))
}

fn unexpected(name: &str, problem: &str) -> Error {
    Error::unreadable(format!("{name}'s reply is not as expected: {problem}"))
}
