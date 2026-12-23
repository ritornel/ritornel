//! What is asked of the network about a disc: which rips others have made of
//! it, which album it is, its cover, and how far off the drive reads. What
//! leaves the machine is the disc's table of contents and the MusicBrainz IDs
//! it leads to.

use std::fmt;
use std::time::Duration;

use reqwest::redirect::Policy;
use ritornel_source::{Catalogue, Priority};
use tokio::sync::OnceCell;

use crate::accuraterip;
use crate::album::{self, Album};
use crate::ctdb;
use crate::drive::Model;
use crate::extract::Known;
use crate::toc::DiscToc;

const USER_AGENT: &str = concat!(
    "Ritornel/",
    env!("CARGO_PKG_VERSION"),
    " ( https://ritornel.app )"
);
const TIMEOUT: Duration = Duration::from_secs(10);
const PAUSES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];
/// The most a reply may hold: a cover is the largest.
const MAX_BYTES: usize = 32 * 1024 * 1024;
const DRIVE_OFFSETS: &str = "https://www.accuraterip.com/accuraterip/DriveOffsets.bin";

#[derive(Debug)]
pub struct Lookup {
    client: reqwest::Client,
    /// For the services that send no one on to another address.
    direct: reqwest::Client,
    /// AccurateRip's list of drives, once it has been had.
    offsets: OnceCell<Vec<u8>>,
}

/// A lookup that got no answer, and what was asked.
#[derive(Debug)]
pub struct Failed(pub &'static str, pub String);

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} did not answer: {}", self.0, self.1)
    }
}

impl std::error::Error for Failed {}

/// A picture as it came.
#[derive(Debug, Clone)]
pub struct Cover {
    pub bytes: Vec<u8>,
    pub mime: String,
}

impl Lookup {
    pub fn new() -> Result<Self, Failed> {
        let client = |redirects| {
            reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(TIMEOUT)
                .redirect(redirects)
                .build()
                .map_err(|error| Failed("the network", error.to_string()))
        };
        Ok(Self {
            client: client(Policy::default())?,
            direct: client(Policy::none())?,
            offsets: OnceCell::new(),
        })
    }

    /// What AccurateRip or CTDB answers.
    async fn get(&self, of: &'static str, url: &str) -> Result<Option<Cover>, Failed> {
        patiently(async || get(&self.direct, of, url).await).await
    }

    /// What AccurateRip and CTDB hold of the disc. One that does not answer
    /// leaves the other's word.
    pub async fn known(&self, toc: &DiscToc) -> (Known, Vec<Failed>) {
        let id = toc.accurate_rip();
        let (accurate, ctdb) = (accuraterip::url(id), ctdb::url(toc));
        let (accurate, ctdb) =
            tokio::join!(self.get("AccurateRip", &accurate), self.get("CTDB", &ctdb));
        let mut known = Known::default();
        let mut failed = Vec::new();
        match accurate {
            Ok(Some(reply)) => known.pressings = accuraterip::parse(&reply.bytes, id),
            Ok(None) => {}
            Err(error) => failed.push(error),
        }
        match ctdb {
            Ok(Some(reply)) => match ctdb::parse(&String::from_utf8_lossy(&reply.bytes), toc) {
                Ok(entries) => known.entries = entries,
                Err(error) => failed.push(Failed("CTDB", error.to_string())),
            },
            Ok(None) => {}
            Err(error) => failed.push(error),
        }
        (known, failed)
    }

    pub async fn parity(&self, entry: &ctdb::Entry) -> Result<Option<Vec<u8>>, Failed> {
        let Some(url) = &entry.parity else {
            return Ok(None);
        };
        Ok(self.get("CTDB", url).await?.map(|reply| reply.bytes))
    }

    /// The releases that hold the disc.
    pub async fn albums(
        &self,
        catalogue: &dyn Catalogue,
        toc: &DiscToc,
    ) -> Result<Vec<Album>, Failed> {
        let Some(disc_id) = toc.musicbrainz() else {
            return Ok(Vec::new());
        };
        let question = catalogue.disc(&disc_id);
        let reply = patiently(async || {
            let reply = catalogue.ask(&question, Priority::Interactive).await;
            reply.map_err(|error| Failed("MusicBrainz", error.to_string()))
        })
        .await?;
        Ok(album::read(&reply.body, &disc_id, toc.audio().len()))
    }

    /// The front of a release, or of its album in another edition.
    pub async fn cover(&self, album: &Album) -> Result<Option<Cover>, Failed> {
        let release = album
            .has_cover
            .then(|| format!("release/{}", album.release_id));
        let group = album
            .group_id
            .as_ref()
            .map(|id| format!("release-group/{id}"));
        for of in [release, group].into_iter().flatten() {
            let url = format!("https://coverartarchive.org/{of}/front-1200");
            if let Some(cover) =
                patiently(async || get(&self.client, "the Cover Art Archive", &url).await).await?
                && cover.mime.starts_with("image/")
            {
                return Ok(Some(cover));
            }
        }
        Ok(None)
    }

    /// How many samples late a drive reads, from AccurateRip's list. One off by
    /// more than its sums allow for is not believed.
    pub async fn offset(&self, model: &Model) -> Result<Option<i32>, Failed> {
        let list = self.offsets.get_or_try_init(async || {
            let list = self.get("AccurateRip", DRIVE_OFFSETS).await?;
            Ok(list.map_or_else(Vec::new, |list| list.bytes))
        });
        let offset = find_offset(list.await?, model);
        Ok(offset.filter(|offset| offset.unsigned_abs() as usize <= accuraterip::REACH))
    }
}

/// A reply's body and type. `None` if there is no such thing there.
async fn get(
    client: &reqwest::Client,
    of: &'static str,
    url: &str,
) -> Result<Option<Cover>, Failed> {
    let failed = |error: reqwest::Error| Failed(of, error.without_url().to_string());
    let mut reply = client.get(url).send().await.map_err(failed)?;
    if reply.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    reply = reply.error_for_status().map_err(failed)?;
    if !reply.status().is_success() {
        return Err(Failed(of, format!("it answered {}", reply.status())));
    }
    let mime = reply
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|mime| mime.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(failed)? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err(Failed(of, "the reply is too large".to_owned()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(Cover { bytes, mime }))
}

/// Asks again, twice at most and after a pause, when there was no answer: a
/// free service is often too busy for a moment.
async fn patiently<T>(ask: impl AsyncFn() -> Result<T, Failed>) -> Result<T, Failed> {
    for pause in PAUSES {
        if let Ok(answer) = ask().await {
            return Ok(answer);
        }
        tokio::time::sleep(pause).await;
    }
    ask().await
}

/// Finds a drive in AccurateRip's list: 69 bytes each, the offset, the name
/// as `Vendor - Product`, and how many people found it so.
fn find_offset(list: &[u8], model: &Model) -> Option<i32> {
    let plain = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let wanted = plain(&format!("{}{}", model.vendor, model.product));
    list.as_chunks::<69>()
        .0
        .iter()
        .filter_map(|entry| {
            let (offset, rest) = entry.split_first_chunk::<2>()?;
            let (name, rest) = rest.split_at_checked(33)?;
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            let name = String::from_utf8_lossy(name.get(..end)?);
            (plain(&name) == wanted).then(|| {
                (
                    rest.first().copied(),
                    i32::from(i16::from_le_bytes(*offset)),
                )
            })
        })
        .max_by_key(|(found_by, _)| *found_by)
        .map(|(_, offset)| offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_is_found_by_its_name_most_agreed_first() {
        let entry = |offset: i16, name: &str, found_by: u8| {
            let mut entry = offset.to_le_bytes().to_vec();
            entry.extend(name.as_bytes());
            entry.resize(35, 0);
            entry.push(found_by);
            entry.resize(69, 0);
            entry
        };
        let list = [
            entry(102, "ACME     - DVD-ROM Z9", 40),
            entry(6, "Acme     - DVD+/-RW X1", 2),
            entry(667, "Acme     - DVD+-RW X1", 90),
        ]
        .concat();
        let model = |product: &str| Model {
            vendor: "Acme    ".to_owned(),
            product: product.to_owned(),
            revision: String::new(),
        };
        assert_eq!(find_offset(&list, &model("DVD+/-RW X1")), Some(667));
        assert_eq!(find_offset(&list, &model("DVD-ROM Z9")), Some(102));
        assert_eq!(find_offset(&list, &model("DVD-ROM Z8")), None);
    }
}
