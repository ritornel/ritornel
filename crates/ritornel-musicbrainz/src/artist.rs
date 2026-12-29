//! What MusicBrainz says that an artist is, and where else it knows them.

use ritornel_source::{
    BoxFuture, CreditSource, Description, Error, ExternalId, MemberLink, Priority, SubjectKind,
    SubjectLinks, SubjectSource, is_wikidata_id,
};
use serde::Deserialize;
use url::Url;

use crate::release::{ARTIST, discogs_number, discogs_path};
use crate::{MusicBrainz, is_not_found};

/// The most a reply may hold: several times what that of an orchestra with a thousand
/// members and hundreds of links does.
const MAX_ARTIST_BYTES: usize = 4 * 1024 * 1024;

impl SubjectSource for MusicBrainz {
    fn description(&self) -> &Description {
        CreditSource::description(self)
    }

    fn links<'a>(
        &'a self,
        artist: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<SubjectLinks>, Error>> {
        self.client.operation(async move {
            let id = artist.mbid_of(ARTIST).ok_or_else(|| {
                Error::source("MusicBrainz is asked for links only by an artist's ID")
            })?;
            let path = format!("artist/{id}?inc=url-rels+artist-rels&fmt=json");
            let reply = self
                .client
                .join(priority)
                .get(&path, MAX_ARTIST_BYTES)
                .await?;
            if is_not_found(&reply)? {
                return Ok(None);
            }
            read_links(&reply.body).map(Some)
        })
    }
}

/// The parts of the reply that are read. The list comes even when it is empty, so
/// a reply without it is a failure and never an artist without links.
#[derive(Deserialize)]
struct Artist {
    /// None for an artist that nobody has given one.
    #[serde(rename = "type")]
    kind: Option<String>,
    relations: Vec<Relation>,
}

#[derive(Deserialize)]
struct Relation {
    #[serde(rename = "type")]
    kind: String,
    /// Whether it is no longer so.
    #[serde(default)]
    ended: bool,
    /// A date, or a part of one.
    begin: Option<String>,
    end: Option<String>,
    /// `backward` where the artist that was asked about is the target.
    direction: Option<String>,
    #[serde(default)]
    attributes: Vec<String>,
    /// What it leads to: an address, or another artist.
    url: Option<Address>,
    artist: Option<Related>,
}

#[derive(Deserialize)]
struct Address {
    resource: String,
}

#[derive(Deserialize)]
struct Related {
    id: String,
    #[serde(rename = "type")]
    kind: Option<String>,
}

fn subject_kind(said: Option<&str>) -> SubjectKind {
    match said {
        Some("Person") => SubjectKind::Person,
        Some("Group" | "Orchestra" | "Choir") => SubjectKind::Group,
        Some("Other" | "Character") => SubjectKind::Other,
        _ => SubjectKind::Unknown,
    }
}

fn read_links(body: &str) -> Result<SubjectLinks, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let artist: Artist = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        Error::unreadable(format!(
            "MusicBrainz's artist reply is not as expected: line {line}, column {column}"
        ))
    })?;
    // The first of a kind, where there are several.
    let link = |kind: &str, id_at: fn(&Url) -> Option<String>| {
        let mut links = artist.relations.iter();
        links.find_map(|of| {
            let is_one = of.kind == kind && !of.ended;
            is_one.then(|| id_at(&Url::parse(&of.url.as_ref()?.resource).ok()?))?
        })
    };
    Ok(SubjectLinks {
        kind: subject_kind(artist.kind.as_deref()),
        wikidata: link("wikidata", wikidata_id),
        discogs: link("discogs", discogs_artist),
        members: artist.relations.iter().filter_map(member).collect(),
    })
}

/// The member of a group that a relation of the group names. Another group within it, or
/// whatever else is known to be no person, is none.
fn member(of: &Relation) -> Option<MemberLink> {
    let is_member = of.kind == "member of band" && of.direction.as_deref() == Some("backward");
    let artist = of.artist.as_ref().filter(|_| is_member)?;
    let kind = subject_kind(artist.kind.as_deref());
    if matches!(kind, SubjectKind::Group | SubjectKind::Other) {
        return None;
    }
    Some(MemberLink {
        mbid: ExternalId::new(ARTIST, &artist.id).mbid_of(ARTIST)?,
        begin_year: year(of.begin.as_deref()),
        end_year: year(of.end.as_deref()),
        ended: of.ended,
        guest_or_touring: of.attributes.iter().any(|of| is_guest(of)),
    })
}

/// Whether an attribute of a membership says that they did not belong to the group. The
/// others name what they play, or say that they founded it.
fn is_guest(attribute: &str) -> bool {
    const GUEST: [&str; 5] = ["additional", "guest", "session", "substitute", "touring"];
    let mut words = attribute.split(|of: char| !of.is_alphanumeric());
    words.any(|word| GUEST.iter().any(|of| word.eq_ignore_ascii_case(of)))
}

/// The year of a date such as `1987`, `1987-05` or `1987-05-01`. MusicBrainz writes question
/// marks for a part that is not known. What is no such date has no year.
fn year(date: Option<&str>) -> Option<i32> {
    let mut parts = date?.split('-');
    let number = |part: &str, len: usize| {
        let is_number = part.len() == len && part.bytes().all(|of| of.is_ascii_digit());
        part.parse::<i32>().ok().filter(|of| is_number && *of > 0)
    };
    let year = number(parts.next()?, 4)?;
    let mut is_within = |most: i32| {
        let part = parts.next();
        part.is_none_or(|of| of == "??" || number(of, 2).is_some_and(|of| of <= most))
    };
    (is_within(12) && is_within(31) && parts.next().is_none()).then_some(year)
}

/// The item at a Wikidata address: `/wiki/Q42`, or `/entity/Q42`.
fn wikidata_id(address: &Url) -> Option<String> {
    let at_wikidata = matches!(address.scheme(), "http" | "https")
        && matches!(
            address.host_str(),
            Some("www.wikidata.org" | "wikidata.org")
        );
    let mut path = address.path_segments().filter(|_| at_wikidata)?;
    let is_item = matches!(path.next(), Some("wiki" | "entity"));
    let id = path.next().filter(|id| is_item && is_wikidata_id(id))?;
    path.next().is_none().then(|| id.to_owned())
}

/// The number of the artist at a Discogs address: `/artist/1234`, whatever
/// follows it.
fn discogs_artist(address: &Url) -> Option<String> {
    match discogs_path(address)?[..] {
        ["artist", page, ..] => discogs_number(page).map(str::to_owned),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use ritornel_source::Priority::Interactive;
    use serde_json::{Value, json};

    use super::*;
    use crate::fake::FakeMusicBrainz;

    const ID: &str = "0000000a-0000-4000-8000-000000000000";

    fn to(kind: &str, resource: &str, ended: bool) -> Value {
        json!({
            "type": kind, "target-type": "url", "direction": "forward", "ended": ended,
            "attributes": [], "begin": null, "end": null,
            "url": {"id": ID, "resource": resource},
        })
    }

    fn artist(kind: Value, relations: &[Value]) -> String {
        let artist = json!({
            "id": ID, "name": "Wren Calloway", "sort-name": "Calloway, Wren", "type": kind,
            "type-id": null, "disambiguation": "", "relations": relations,
        });
        artist.to_string()
    }

    async fn asked(fake: &FakeMusicBrainz, id: &str) -> Result<Option<SubjectLinks>, Error> {
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let id = ExternalId::new(ARTIST, id);
        musicbrainz.links(&id, Interactive).await
    }

    #[tokio::test]
    async fn links_that_have_not_ended_are_read() {
        let fake = FakeMusicBrainz::start();
        let relations = [
            to("official homepage", "https://wren.example/", false),
            to("wikidata", "https://www.wikidata.org/wiki/Q41", true),
            to("discogs", "https://www.discogs.com/artist/71", true),
            to("wikidata", "https://www.wikidata.org/wiki/Q42", false),
            to("discogs", "https://www.discogs.com/artist/72", false),
            to("discogs", "https://www.discogs.com/artist/73", false),
        ];
        fake.reply(ID, 200, &artist(json!("Person"), &relations));
        let links = asked(&fake, &ID.to_uppercase()).await.unwrap().unwrap();
        let expected = SubjectLinks {
            kind: SubjectKind::Person,
            wikidata: Some("Q42".to_owned()),
            discogs: Some("72".to_owned()),
            members: Vec::new(),
        };
        assert_eq!(links, expected);
        let path = format!("/ws/2/artist/{ID}?inc=url-rels+artist-rels&fmt=json");
        assert_eq!(fake.seen()[0].path, path);
    }

    /// A membership of the artist with this number, from the side of the group.
    fn has(number: u32, dates: [Option<&str>; 2], ended: bool, attributes: &[&str]) -> Value {
        json!({
            "type": "member of band", "target-type": "artist", "direction": "backward",
            "ended": ended, "begin": dates[0], "end": dates[1], "attributes": attributes,
            "attribute-values": {}, "source-credit": "", "target-credit": "",
            "artist": {
                "id": format!("0000000B-0000-4000-8000-{number:012}"),
                "name": "Ada Quill", "sort-name": "Quill, Ada", "type": "Person",
            },
        })
    }

    #[test]
    fn members_of_a_group_are_read_beside_its_links() {
        let mut forward = has(8, [None, None], false, &[]);
        forward["direction"] = json!("forward");
        let mut other = has(9, [None, None], false, &[]);
        other["type"] = json!("tribute");
        let mut damaged = has(9, [None, None], false, &[]);
        damaged["artist"]["id"] = json!("no ID");
        let mut nobody = has(9, [None, None], false, &[]);
        nobody["artist"] = json!(null);
        let relations = [
            has(
                1,
                [Some("1980"), Some("1987-05-01")],
                true,
                &["guitar", "original"],
            ),
            to("wikidata", "https://www.wikidata.org/wiki/Q42", false),
            has(1, [Some("1991-02"), None], false, &["founder"]),
            has(2, [Some("????-05"), Some("")], true, &["guest"]),
            has(3, [None, None], false, &["drums (drum set)", "Additional"]),
            forward,
            other,
            damaged,
            nobody,
            to("discogs", "https://www.discogs.com/artist/72", false),
        ];
        let links = read_links(&artist(json!("Group"), &relations)).unwrap();
        assert_eq!(
            (links.wikidata.as_deref(), links.discogs.as_deref()),
            (Some("Q42"), Some("72"))
        );
        let member = |number: u32, years: [Option<i32>; 2], ended, guest_or_touring| MemberLink {
            mbid: format!("0000000b-0000-4000-8000-{number:012}"),
            begin_year: years[0],
            end_year: years[1],
            ended,
            guest_or_touring,
        };
        let expected = [
            member(1, [Some(1980), Some(1987)], true, false),
            member(1, [Some(1991), None], false, false),
            member(2, [None, None], true, true),
            member(3, [None, None], false, true),
        ];
        assert_eq!(links.members, expected);
    }

    #[test]
    fn only_a_person_is_a_member() {
        for (kind, is_member) in [
            (json!("Person"), true),
            (json!(null), true),
            (json!("Something new"), true),
            (json!("Group"), false),
            (json!("Orchestra"), false),
            (json!("Choir"), false),
            (json!("Other"), false),
            (json!("Character"), false),
        ] {
            let mut of = has(1, [Some("1980"), None], false, &[]);
            of["artist"]["type"] = kind.clone();
            let links = read_links(&artist(json!("Group"), &[of])).unwrap();
            assert_eq!(!links.members.is_empty(), is_member, "{kind}");
        }
        let mut untyped = has(1, [None, None], false, &[]);
        untyped["artist"].as_object_mut().unwrap().remove("type");
        let links = read_links(&artist(json!("Group"), &[untyped])).unwrap();
        assert_eq!(links.members.len(), 1);
    }

    #[test]
    fn year_is_of_a_whole_date() {
        for (date, expected) in [
            ("2005", Some(2005)),
            ("2005-07", Some(2005)),
            ("2005-07-31", Some(2005)),
            ("2005-??-12", Some(2005)),
            ("0000", None),
            ("0000-05", None),
            ("-2005", None),
            ("+205", None),
            ("205", None),
            ("????-05", None),
            ("2005-invalid", None),
            ("2005-", None),
            ("2005-7", None),
            ("2005-13", None),
            ("2005-07-00", None),
            ("2005-07-32", None),
            ("2005-07-01-01", None),
            ("2005-07-01T00", None),
            ("", None),
        ] {
            assert_eq!(year(Some(date)), expected, "{date}");
        }
        assert_eq!(year(None), None);
    }

    #[test]
    fn markers_of_a_guest_are_whole_words() {
        for of in [
            "guest",
            "Touring",
            "additional",
            "substitute",
            "session musician",
        ] {
            assert!(is_guest(of), "{of}");
        }
        for of in [
            "original",
            "founder",
            "eponymous",
            "lead vocals",
            "guitar",
            "",
        ] {
            assert!(!is_guest(of), "{of}");
        }
    }

    #[test]
    fn kind_is_read_from_the_type() {
        for (kind, expected) in [
            (json!("Person"), SubjectKind::Person),
            (json!("Group"), SubjectKind::Group),
            (json!("Orchestra"), SubjectKind::Group),
            (json!("Choir"), SubjectKind::Group),
            (json!("Character"), SubjectKind::Other),
            (json!("Other"), SubjectKind::Other),
            (json!("Something new"), SubjectKind::Unknown),
            (json!(null), SubjectKind::Unknown),
        ] {
            let links = read_links(&artist(kind.clone(), &[])).unwrap();
            assert_eq!(links.kind, expected, "{kind}");
            assert_eq!((links.wikidata, links.discogs), (None, None));
        }
        let bare = read_links(r#"{"relations":[]}"#).unwrap();
        assert_eq!(bare.kind, SubjectKind::Unknown);
    }

    #[test]
    fn only_items_of_wikidata_are_links() {
        let id = |address: &str| wikidata_id(&Url::parse(address).unwrap());
        for address in [
            "https://www.wikidata.org/wiki/Q42",
            "http://www.wikidata.org/entity/Q42",
            "https://www.wikidata.org/entity/Q42?uselang=de#P18",
        ] {
            assert_eq!(id(address).as_deref(), Some("Q42"), "{address}");
        }
        for address in [
            "https://www.wikidata.org/wiki/Property:P18",
            "https://www.wikidata.org/wiki/Q042",
            "https://www.wikidata.org/wiki/Q42/history",
            "https://www.wikidata.org/Q42",
            "https://www.wikidata.org.example/wiki/Q42",
            "ftp://www.wikidata.org/wiki/Q42",
        ] {
            assert_eq!(id(address), None, "{address}");
        }
    }

    #[test]
    fn only_artists_of_discogs_are_links() {
        let id = |address: &str| discogs_artist(&Url::parse(address).unwrap());
        for address in [
            "https://www.discogs.com/artist/72",
            "https://www.discogs.com/artist/72-Wren-Calloway?type=Credits",
            "https://www.discogs.com/de/artist/72-Wren-Calloway/images",
        ] {
            assert_eq!(id(address).as_deref(), Some("72"), "{address}");
        }
        for address in [
            "https://www.discogs.com/artist/0",
            "https://www.discogs.com/artist/Wren+Calloway",
            "https://www.discogs.com/artist/",
            "https://www.discogs.com/label/72",
            "https://discogs.example/artist/72",
        ] {
            assert_eq!(id(address), None, "{address}");
        }
    }

    #[tokio::test]
    async fn no_such_artist_is_an_answer() {
        let fake = FakeMusicBrainz::start();
        assert_eq!(asked(&fake, ID).await, Ok(None));
        fake.reply(ID, 404, r#"{"error":"Sign in"}"#);
        assert!(asked(&fake, ID).await.is_err());
    }

    #[tokio::test]
    async fn unexpected_reply_is_a_failure_that_does_not_quote_it() {
        let fake = FakeMusicBrainz::start();
        for body in ["SENTINEL", "{}", r#"{"relations":["SENTINEL"]}"#] {
            fake.reply(ID, 200, body);
            let failed = asked(&fake, ID).await.unwrap_err();
            assert!(failed.is_unreadable(), "{failed}");
            assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
        }
    }

    #[tokio::test]
    async fn nothing_is_sent_for_what_is_no_artist() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        for (scheme, id) in [
            (ARTIST, "../release"),
            (ARTIST, ""),
            (ARTIST, "0000000a000040008000000000000000"),
            ("musicbrainz:release", ID),
        ] {
            let id = ExternalId::new(scheme, id);
            assert!(musicbrainz.links(&id, Interactive).await.is_err());
        }
        assert_eq!(fake.seen(), []);
    }
}
