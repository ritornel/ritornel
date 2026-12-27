//! What MusicBrainz says that an artist is, and where else it knows them.

use ritornel_source::{
    BoxFuture, CreditSource, Description, Error, ExternalId, Priority, SubjectKind, SubjectLinks,
    SubjectSource, is_wikidata_id,
};
use serde::Deserialize;
use url::Url;

use crate::release::{ARTIST, discogs_number, discogs_path};
use crate::{MusicBrainz, is_not_found};

/// The most a reply may hold: ten times what that of an artist with hundreds of
/// links does.
const MAX_ARTIST_BYTES: usize = 1024 * 1024;

impl MusicBrainz {
    /// Asks what the artist with this MusicBrainz ID is, and for their IDs at
    /// other services. `None` if there is no such artist. It keeps to the limits
    /// that every other lookup does.
    pub async fn subject_links(
        &self,
        artist: &ExternalId,
        priority: Priority,
    ) -> Result<Option<SubjectLinks>, Error> {
        let id = artist.mbid_of(ARTIST).ok_or_else(|| {
            Error::source("MusicBrainz is asked for links only by an artist's ID")
        })?;
        let path = format!("artist/{id}?inc=url-rels&fmt=json");
        let reply = self
            .client
            .join(priority)
            .get(&path, MAX_ARTIST_BYTES)
            .await?;
        if is_not_found(&reply)? {
            return Ok(None);
        }
        read_links(&reply.body).map(Some)
    }
}

impl SubjectSource for MusicBrainz {
    fn description(&self) -> &Description {
        CreditSource::description(self)
    }

    fn links<'a>(
        &'a self,
        artist: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<SubjectLinks>, Error>> {
        self.client.operation(self.subject_links(artist, priority))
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
    url: Address,
}

#[derive(Deserialize)]
struct Address {
    resource: String,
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
            is_one.then(|| id_at(&Url::parse(&of.url.resource).ok()?))?
        })
    };
    Ok(SubjectLinks {
        kind: match artist.kind.as_deref() {
            Some("Person") => SubjectKind::Person,
            Some("Group" | "Orchestra" | "Choir") => SubjectKind::Group,
            Some("Other" | "Character") => SubjectKind::Other,
            _ => SubjectKind::Unknown,
        },
        wikidata: link("wikidata", wikidata_id),
        discogs: link("discogs", discogs_artist),
    })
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
        musicbrainz.subject_links(&id, Interactive).await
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
        };
        assert_eq!(links, expected);
        let path = format!("/ws/2/artist/{ID}?inc=url-rels&fmt=json");
        assert_eq!(fake.seen()[0].path, path);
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
    async fn busy_service_may_have_an_answer_later() {
        let fake = FakeMusicBrainz::start();
        fake.reply(ID, 503, "");
        let busy = asked(&fake, ID).await.unwrap_err();
        assert!(!busy.is_unreadable() && !busy.is_denied(), "{busy}");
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
            assert!(musicbrainz.subject_links(&id, Interactive).await.is_err());
        }
        assert_eq!(fake.seen(), []);
    }
}
