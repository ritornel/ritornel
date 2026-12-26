//! What is asked of the network about a disc: which rips others have made of
//! it, which album it is, its cover, and how far off the drive reads. What
//! leaves the machine is the disc's table of contents and the MusicBrainz or
//! Discogs IDs it leads to.

use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::redirect::Policy;
use ritornel_source::{Catalogue, DiscSource, Priority, ReleaseDetailsSource};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::OnceCell;

use crate::accuraterip;
use crate::album::{self, Album, MetadataSource};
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
const COVER_ART_BASE: &str = "https://coverartarchive.org";
const DRIVE_OFFSET_RECORD_BYTES: usize = 69;
const SESSION_GAP: u32 = 11_400;

/// Outcome of a single lookup, keeping matched results, clean misses, disabled
/// providers, and transport/parse failures distinct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LookupOutcome<T> {
    Matched(T),
    NoMatch,
    Disabled,
    Failed(String),
}

impl<T> LookupOutcome<T> {
    /// Whether this lookup produced a match.
    pub fn is_matched(&self) -> bool {
        matches!(self, Self::Matched(_))
    }

    /// Consumes the outcome and returns the matched value, if any.
    pub fn into_matched(self) -> Option<T> {
        match self {
            Self::Matched(value) => Some(value),
            Self::NoMatch | Self::Disabled | Self::Failed(_) => None,
        }
    }
}

/// Controls which online lookup services may be contacted for a rip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupPolicy {
    pub online: bool,
    pub musicbrainz: bool,
    pub discogs: bool,
    pub accuraterip: bool,
    pub ctdb: bool,
    pub cover_art: bool,
    pub drive_offsets: bool,
}

impl Default for LookupPolicy {
    fn default() -> Self {
        Self::all_online()
    }
}

impl LookupPolicy {
    /// Enables every lookup service.
    pub const fn all_online() -> Self {
        Self {
            online: true,
            musicbrainz: true,
            discogs: true,
            accuraterip: true,
            ctdb: true,
            cover_art: true,
            drive_offsets: true,
        }
    }

    /// Disables every online lookup service (local caches remain readable).
    pub const fn offline() -> Self {
        Self {
            online: false,
            musicbrainz: false,
            discogs: false,
            accuraterip: false,
            ctdb: false,
            cover_art: false,
            drive_offsets: false,
        }
    }
}

/// Where a drive's read offset came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OffsetSource {
    Calibrated,
    AccurateRipDb,
    Manual,
    #[default]
    Unknown,
}

/// Drive read offset lookup result with provenance and lookup outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveOffsetResult {
    pub samples: Option<i16>,
    pub source: OffsetSource,
    pub confidence: Option<u16>,
    pub outcome: LookupOutcome<()>,
}

/// Verification database results alongside separate AccurateRip and CTDB
/// outcomes so logs and UI distinguish misses, disabled services, and failures.
#[derive(Debug, Clone)]
pub struct KnownWithStatus {
    pub known: Known,
    pub ar_outcome: LookupOutcome<()>,
    pub ctdb_outcome: LookupOutcome<()>,
}

impl Default for KnownWithStatus {
    fn default() -> Self {
        Self {
            known: Known::default(),
            ar_outcome: LookupOutcome::Disabled,
            ctdb_outcome: LookupOutcome::Disabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DriveOffsetsMeta {
    entries: usize,
    bytes: usize,
    blake3: String,
    fetched_at: String,
}

#[derive(Debug)]
pub struct Lookup {
    client: reqwest::Client,
    /// For the services that send no one on to another address.
    direct: reqwest::Client,
    /// AccurateRip's validated list of drives, once loaded or fetched.
    offsets: OnceCell<Vec<u8>>,
    /// Optional persistent cache directory for `drive-offsets.bin`.
    cache_dir: Option<PathBuf>,
    offsets_url: String,
    cover_base_url: String,
    pauses: &'static [Duration],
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
            cache_dir: None,
            offsets_url: DRIVE_OFFSETS.to_owned(),
            cover_base_url: COVER_ART_BASE.to_owned(),
            pauses: &PAUSES,
        })
    }

    /// Configures a persistent cache directory for validated drive offsets
    /// (`drive-offsets.bin` and `drive-offsets.json`).
    pub fn with_cache_dir(mut self, path: PathBuf) -> Self {
        self.cache_dir = Some(path);
        self
    }

    /// What AccurateRip or CTDB answers.
    async fn get(&self, of: &'static str, url: &str) -> Result<Option<Cover>, Failed> {
        patiently(self.pauses, async || get(&self.direct, of, url).await).await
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

    /// Policy-enforcing AccurateRip and CTDB lookup that keeps each service's
    /// outcome distinct.
    pub async fn known_with_policy(&self, toc: &DiscToc, policy: LookupPolicy) -> KnownWithStatus {
        let id = toc.accurate_rip();
        let ar_fut = async {
            if !policy.online || !policy.accuraterip {
                return (Vec::new(), LookupOutcome::Disabled);
            }
            let url = accuraterip::url(id);
            match self.get("AccurateRip", &url).await {
                Ok(Some(reply)) => {
                    let pressings = accuraterip::parse(&reply.bytes, id);
                    if pressings.is_empty() && !reply.bytes.is_empty() {
                        (
                            Vec::new(),
                            LookupOutcome::Failed(
                                "AccurateRip reply could not be parsed".to_owned(),
                            ),
                        )
                    } else if pressings.is_empty() {
                        (Vec::new(), LookupOutcome::NoMatch)
                    } else {
                        (pressings, LookupOutcome::Matched(()))
                    }
                }
                Ok(None) => (Vec::new(), LookupOutcome::NoMatch),
                Err(error) => (Vec::new(), LookupOutcome::Failed(error.to_string())),
            }
        };
        let ctdb_fut = async {
            if !policy.online || !policy.ctdb {
                return (Vec::new(), LookupOutcome::Disabled);
            }
            let url = ctdb::url(toc);
            match self.get("CTDB", &url).await {
                Ok(Some(reply)) => match ctdb::parse(&String::from_utf8_lossy(&reply.bytes), toc) {
                    Ok(entries) if entries.is_empty() => (Vec::new(), LookupOutcome::NoMatch),
                    Ok(entries) => (entries, LookupOutcome::Matched(())),
                    Err(error) => (
                        Vec::new(),
                        LookupOutcome::Failed(Failed("CTDB", error.to_string()).to_string()),
                    ),
                },
                Ok(None) => (Vec::new(), LookupOutcome::NoMatch),
                Err(error) => (Vec::new(), LookupOutcome::Failed(error.to_string())),
            }
        };
        let ((pressings, ar_outcome), (entries, ctdb_outcome)) = tokio::join!(ar_fut, ctdb_fut);
        KnownWithStatus {
            known: Known { pressings, entries },
            ar_outcome,
            ctdb_outcome,
        }
    }

    pub async fn parity(&self, entry: &ctdb::Entry) -> Result<Option<Vec<u8>>, Failed> {
        let Some(url) = &entry.parity else {
            return Ok(None);
        };
        Ok(self.get("CTDB", url).await?.map(|reply| reply.bytes))
    }

    /// Policy-enforcing CTDB parity download so offline rips never contact
    /// CTDB for parity data.
    pub async fn parity_with_policy(
        &self,
        entry: &ctdb::Entry,
        policy: LookupPolicy,
    ) -> LookupOutcome<Vec<u8>> {
        if !policy.online || !policy.ctdb {
            return LookupOutcome::Disabled;
        }
        let Some(url) = &entry.parity else {
            return LookupOutcome::NoMatch;
        };
        match self.get("CTDB", url).await {
            Ok(Some(reply)) => LookupOutcome::Matched(reply.bytes),
            Ok(None) => LookupOutcome::NoMatch,
            Err(error) => LookupOutcome::Failed(error.to_string()),
        }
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
        let reply = patiently(self.pauses, async || {
            let reply = catalogue.ask(&question, Priority::Interactive).await;
            reply.map_err(|error| Failed("MusicBrainz", error.to_string()))
        })
        .await?;
        Ok(album::read(&reply.body, &disc_id, toc.audio().len()))
    }

    /// Policy-enforcing disc-ID lookup via [`Catalogue`], rejecting malformed
    /// or mismatched JSON replies as [`LookupOutcome::Failed`].
    pub async fn albums_with_policy(
        &self,
        catalogue: Option<&dyn Catalogue>,
        toc: &DiscToc,
        policy: LookupPolicy,
    ) -> LookupOutcome<Vec<Album>> {
        if !policy.online || !policy.musicbrainz {
            return LookupOutcome::Disabled;
        }
        let Some(catalogue) = catalogue else {
            return LookupOutcome::Disabled;
        };
        let Some(disc_id) = toc.musicbrainz() else {
            return LookupOutcome::NoMatch;
        };
        let question = catalogue.disc(&disc_id);
        let reply = match catalogue.ask(&question, Priority::Interactive).await {
            Ok(reply) => reply,
            Err(error) => return LookupOutcome::Failed(error.to_string()),
        };
        if reply.status == 404 {
            return if is_musicbrainz_not_found(&reply.body) {
                LookupOutcome::NoMatch
            } else {
                LookupOutcome::Failed(
                    "MusicBrainz's 404 reply was not a Not Found answer".to_owned(),
                )
            };
        }
        if reply.status != 200 {
            return LookupOutcome::Failed(format!("MusicBrainz answered {}", reply.status));
        }
        match album::parse_musicbrainz(&reply.body, &disc_id, toc.audio().len()) {
            Ok(albums) if albums.is_empty() => LookupOutcome::NoMatch,
            Ok(albums) => LookupOutcome::Matched(albums),
            Err(reason) => LookupOutcome::Failed(reason),
        }
    }

    /// Fuzzy TOC lookup via [`DiscSource::close_releases`]. Every returned
    /// [`Album`] is marked `approximate: true`.
    pub async fn fuzzy_albums(
        &self,
        disc_source: Option<&dyn DiscSource>,
        toc: &DiscToc,
        policy: LookupPolicy,
    ) -> LookupOutcome<Vec<Album>> {
        if !policy.online || !policy.musicbrainz {
            return LookupOutcome::Disabled;
        }
        let Some(disc_source) = disc_source else {
            return LookupOutcome::Disabled;
        };
        let Some(source_toc) = audio_source_toc(toc) else {
            return LookupOutcome::NoMatch;
        };
        let audio_tracks = source_toc.starts.len();
        let close = match disc_source
            .close_releases(&source_toc, Priority::Interactive)
            .await
        {
            Ok(close) => close,
            Err(error) => return LookupOutcome::Failed(error.to_string()),
        };
        let albums: Vec<Album> = close
            .releases
            .iter()
            .flat_map(|release| Album::from_disc_release(release, audio_tracks, true))
            .collect();
        if albums.is_empty() {
            LookupOutcome::NoMatch
        } else {
            LookupOutcome::Matched(albums)
        }
    }

    /// Policy-enforcing rich release details lookup via [`ReleaseDetailsSource`].
    pub async fn release_details(
        &self,
        source: Option<&dyn ReleaseDetailsSource>,
        release_id: &str,
        audio_tracks: usize,
        disc_id: Option<&str>,
        policy: LookupPolicy,
    ) -> LookupOutcome<Vec<Album>> {
        if !policy.online {
            return LookupOutcome::Disabled;
        }
        let Some(source) = source else {
            return LookupOutcome::Disabled;
        };
        let allowed = match source.description().key {
            "musicbrainz" => policy.musicbrainz,
            "discogs" => policy.discogs,
            _ => true,
        };
        if !allowed {
            return LookupOutcome::Disabled;
        }
        let details = match source
            .release_details(release_id, Priority::Interactive)
            .await
        {
            Ok(Some(details)) => details,
            Ok(None) => return LookupOutcome::NoMatch,
            Err(error) => return LookupOutcome::Failed(error.to_string()),
        };
        let albums = Album::from_details(&details, audio_tracks, disc_id, None);
        if albums.is_empty() {
            LookupOutcome::NoMatch
        } else {
            LookupOutcome::Matched(albums)
        }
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
            let url = format!("{}/{of}/front-1200", self.cover_base_url);
            if let Some(cover) = patiently(self.pauses, async || {
                get(&self.client, "the Cover Art Archive", &url).await
            })
            .await?
                && cover.mime.starts_with("image/")
            {
                return Ok(Some(cover));
            }
        }
        Ok(None)
    }

    /// Policy-enforcing edition-specific cover lookup. Never substitutes a
    /// release-group cover from another edition.
    pub async fn cover_for_edition(
        &self,
        album: &Album,
        policy: LookupPolicy,
    ) -> LookupOutcome<Cover> {
        if !policy.online || !policy.cover_art {
            return LookupOutcome::Disabled;
        }
        if !album.has_cover || album.source != MetadataSource::MusicBrainz {
            return LookupOutcome::NoMatch;
        }
        let Some(release_id) = ritornel_domain::extract::mbid(&album.release_id) else {
            return LookupOutcome::NoMatch;
        };
        let url = format!("{}/release/{release_id}/front-1200", self.cover_base_url);
        match patiently(self.pauses, async || {
            get(&self.client, "the Cover Art Archive", &url).await
        })
        .await
        {
            Ok(Some(cover)) if cover.mime.starts_with("image/") => LookupOutcome::Matched(cover),
            Ok(Some(_)) => {
                LookupOutcome::Failed("Cover Art Archive did not return an image".to_owned())
            }
            Ok(None) => LookupOutcome::NoMatch,
            Err(error) => LookupOutcome::Failed(error.to_string()),
        }
    }

    /// Loads validated drive offsets from memory or disk cache without hitting
    /// the network.
    fn cached_offsets(&self) -> Option<&[u8]> {
        if let Some(bytes) = self.offsets.get() {
            return Some(bytes.as_slice());
        }
        let dir = self.cache_dir.as_deref()?;
        let bytes = read_offsets_cache(dir)?;
        let _ = self.offsets.set(bytes);
        self.offsets.get().map(Vec::as_slice)
    }

    /// Loads validated drive offsets from memory/disk or fetches and validates
    /// them from AccurateRip. Never stores a 404 or corrupt body in `OnceCell`.
    async fn load_or_fetch_offsets(&self) -> Result<&[u8], Failed> {
        if let Some(cached) = self.cached_offsets() {
            return Ok(cached);
        }
        self.offsets
            .get_or_try_init(async || {
                let Some(reply) = self.get("AccurateRip", &self.offsets_url).await? else {
                    return Err(Failed(
                        "AccurateRip",
                        "DriveOffsets.bin was not found (404)".to_owned(),
                    ));
                };
                if !is_valid_offsets(&reply.bytes) {
                    return Err(Failed(
                        "AccurateRip",
                        format!(
                            "DriveOffsets.bin failed validation ({} bytes)",
                            reply.bytes.len()
                        ),
                    ));
                }
                if let Some(dir) = &self.cache_dir {
                    let _ = write_offsets_cache(dir, &reply.bytes);
                }
                Ok(reply.bytes)
            })
            .await
            .map(Vec::as_slice)
    }

    /// How many samples late a drive reads, from AccurateRip's list. One off by
    /// more than its sums allow for is not believed.
    pub async fn offset(&self, model: &Model) -> Result<Option<i32>, Failed> {
        let list = self.load_or_fetch_offsets().await?;
        let offset = find_offset(list, model);
        Ok(offset.filter(|offset| offset.unsigned_abs() as usize <= accuraterip::REACH))
    }

    /// Policy-enforcing drive offset lookup. Reads a previously cached
    /// `drive-offsets.bin` even when offline, and only hits the network when
    /// `policy.online && policy.drive_offsets` is enabled.
    pub async fn offset_with_policy(
        &self,
        drive: &Model,
        policy: LookupPolicy,
    ) -> DriveOffsetResult {
        let bytes = if let Some(cached) = self.cached_offsets() {
            cached
        } else if !policy.online || !policy.drive_offsets {
            return DriveOffsetResult {
                samples: None,
                source: OffsetSource::Unknown,
                confidence: None,
                outcome: LookupOutcome::Disabled,
            };
        } else {
            match self.load_or_fetch_offsets().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    return DriveOffsetResult {
                        samples: None,
                        source: OffsetSource::Unknown,
                        confidence: None,
                        outcome: LookupOutcome::Failed(error.to_string()),
                    };
                }
            }
        };

        match find_offset_entry(bytes, drive)
            .filter(|(offset, _)| usize::from(offset.unsigned_abs()) <= accuraterip::REACH)
        {
            Some((samples, confidence)) => DriveOffsetResult {
                samples: Some(samples),
                source: OffsetSource::AccurateRipDb,
                confidence: Some(confidence),
                outcome: LookupOutcome::Matched(()),
            },
            None => DriveOffsetResult {
                samples: None,
                source: OffsetSource::Unknown,
                confidence: None,
                outcome: LookupOutcome::NoMatch,
            },
        }
    }
}

fn audio_source_toc(toc: &DiscToc) -> Option<ritornel_source::Toc> {
    let audio = toc.audio();
    let (last, end) = audio.last()?;
    let data = toc.entries.iter().find(|entry| entry.number > last.number);
    let audio_end = match data.filter(|_| toc.audio_end.is_some()) {
        Some(data) => data.start.checked_sub(SESSION_GAP)?,
        None => *end,
    };
    Some(ritornel_source::Toc {
        starts: audio.iter().map(|(e, _)| u64::from(e.start)).collect(),
        lead_out: u64::from(audio_end),
    })
}

fn is_musicbrainz_not_found(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(|error| error.eq_ignore_ascii_case("not found"))
        })
        .unwrap_or(false)
}

fn parse_valid_offset_record(entry: &[u8; DRIVE_OFFSET_RECORD_BYTES]) -> Option<(i16, u16)> {
    let (offset_bytes, rest) = entry.split_first_chunk::<2>()?;
    let (name_field, rest) = rest.split_at_checked(33)?;
    let (conf_bytes, _) = rest.split_first_chunk::<2>()?;
    let end = name_field
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(name_field.len());
    let name_bytes = name_field.get(..end)?;
    if name_bytes.is_empty()
        || !name_bytes.iter().all(|b| (0x20..=0x7E).contains(b))
        || !name_bytes.iter().any(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    let offset = i16::from_le_bytes(*offset_bytes);
    let confidence = u16::from_le_bytes(*conf_bytes);
    if usize::from(offset.unsigned_abs()) > accuraterip::REACH || confidence == 0 {
        return None;
    }
    Some((offset, confidence))
}

fn is_valid_offsets(bytes: &[u8]) -> bool {
    if bytes.len() < DRIVE_OFFSET_RECORD_BYTES
        || !bytes.len().is_multiple_of(DRIVE_OFFSET_RECORD_BYTES)
    {
        return false;
    }
    bytes
        .as_chunks::<DRIVE_OFFSET_RECORD_BYTES>()
        .0
        .iter()
        .any(|entry| parse_valid_offset_record(entry).is_some())
}

fn read_offsets_cache(dir: &Path) -> Option<Vec<u8>> {
    let bin_path = dir.join("drive-offsets.bin");
    let meta_path = dir.join("drive-offsets.json");
    let bytes = fs::read(&bin_path).ok()?;
    if !is_valid_offsets(&bytes) {
        return None;
    }
    let meta_text = fs::read_to_string(&meta_path).ok()?;
    let meta: DriveOffsetsMeta = serde_json::from_str(&meta_text).ok()?;
    let hash = blake3::hash(&bytes).to_hex();
    if meta.bytes != bytes.len()
        || meta.entries != bytes.len() / DRIVE_OFFSET_RECORD_BYTES
        || meta.blake3 != hash.as_str()
    {
        return None;
    }
    Some(bytes)
}

fn write_atomic(dir: &Path, file_name: &str, bytes: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(dir.join(file_name))
        .map_err(|error| error.error)?;
    Ok(())
}

fn write_offsets_cache(dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let meta = DriveOffsetsMeta {
        entries: bytes.len() / DRIVE_OFFSET_RECORD_BYTES,
        bytes: bytes.len(),
        blake3: blake3::hash(bytes).to_hex().to_string(),
        fetched_at: jiff::Timestamp::now().to_string(),
    };
    let meta_json = serde_json::to_vec_pretty(&meta).map_err(std::io::Error::other)?;
    write_atomic(dir, "drive-offsets.bin", bytes)?;
    write_atomic(dir, "drive-offsets.json", &meta_json)?;
    Ok(())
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
async fn patiently<T>(
    pauses: &[Duration],
    ask: impl AsyncFn() -> Result<T, Failed>,
) -> Result<T, Failed> {
    for pause in pauses {
        if let Ok(answer) = ask().await {
            return Ok(answer);
        }
        if !pause.is_zero() {
            tokio::time::sleep(*pause).await;
        }
    }
    ask().await
}

/// Finds a drive in AccurateRip's list: 69 bytes each, the offset, the name
/// as `Vendor - Product`, and how many people found it so.
fn find_offset(list: &[u8], model: &Model) -> Option<i32> {
    find_offset_entry(list, model).map(|(offset, _)| i32::from(offset))
}

fn find_offset_entry(list: &[u8], model: &Model) -> Option<(i16, u16)> {
    let plain = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let wanted = plain(&format!("{}{}", model.vendor, model.product));
    list.as_chunks::<DRIVE_OFFSET_RECORD_BYTES>()
        .0
        .iter()
        .filter_map(|entry| {
            let (offset, confidence) = parse_valid_offset_record(entry)?;
            let name = entry.get(2..35)?;
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            let name = std::str::from_utf8(name.get(..end)?).ok()?;
            (plain(name) == wanted).then_some((offset, confidence))
        })
        .max_by_key(|(_, found_by)| *found_by)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use ritornel_source::{
        BoxFuture, CloseReleases, Description, DetailArtist, DetailCredit, DetailMedium,
        DetailTrack, DiscRelease, Error as SourceError, ExternalId, Medium as SourceMedium,
        Pressing, Question, ReleaseDetails, Reply, Track as SourceTrack, TrackKind,
    };

    use super::*;
    use crate::toc::Entry;

    fn make_entry(offset: i16, name: &str, found_by: u8) -> Vec<u8> {
        let mut entry = offset.to_le_bytes().to_vec();
        entry.extend(name.as_bytes());
        entry.resize(35, 0);
        entry.push(found_by);
        entry.resize(69, 0);
        entry
    }

    fn sample_toc() -> DiscToc {
        DiscToc::checked(
            vec![Entry {
                number: 1,
                start: 0,
                data: false,
                pre_emphasis: false,
            }],
            15_000,
        )
        .unwrap()
    }

    /// Minimal loopback HTTP server returning scripted responses in sequence.
    fn serve_sequence(
        responses: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        std::thread::spawn(move || {
            for (status, mime, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if let Some(path) = req.lines().next().and_then(|l| l.split_whitespace().nth(1)) {
                    seen_bg.lock().unwrap().push(path.to_owned());
                }
                let header = format!(
                    concat!(
                        "HTTP/1.1 {status} OK\r\n",
                        "Content-Type: {mime}\r\n",
                        "Content-Length: {len}\r\n",
                        "Connection: close\r\n\r\n",
                    ),
                    status = status,
                    mime = mime,
                    len = body.len(),
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn test_lookup(offsets_url: String, cover_base_url: String) -> Lookup {
        let mut lookup = Lookup::new().unwrap();
        lookup.offsets_url = offsets_url;
        lookup.cover_base_url = cover_base_url;
        lookup.pauses = &[];
        lookup
    }

    #[test]
    fn drive_is_found_by_its_name_most_agreed_first() {
        let list = [
            make_entry(102, "ACME     - DVD-ROM Z9", 40),
            make_entry(6, "Acme     - DVD+/-RW X1", 2),
            make_entry(667, "Acme     - DVD+-RW X1", 90),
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

    #[tokio::test]
    async fn drive_offsets_does_not_cache_404_or_truncated_and_persists_valid_cache() {
        let valid = make_entry(667, "Acme     - DVD+-RW X1", 90);
        let (base, seen) = serve_sequence(vec![
            (404, "application/octet-stream", Vec::new()),
            (200, "application/octet-stream", vec![1, 2, 3]),
            (200, "application/octet-stream", valid.clone()),
        ]);
        let temp = tempfile::Builder::new()
            .prefix("ritornel-rip-offsets-")
            .tempdir()
            .unwrap();
        let lookup = test_lookup(format!("{base}/DriveOffsets.bin"), base.clone())
            .with_cache_dir(temp.path().to_path_buf());
        let drive = Model {
            vendor: "Acme".to_owned(),
            product: "DVD+-RW X1".to_owned(),
            revision: String::new(),
        };

        // 404 fails and is NOT cached into OnceCell.
        let first = lookup
            .offset_with_policy(&drive, LookupPolicy::all_online())
            .await;
        assert!(matches!(first.outcome, LookupOutcome::Failed(_)));

        // Truncated reply fails and is NOT cached into OnceCell.
        let second = lookup
            .offset_with_policy(&drive, LookupPolicy::all_online())
            .await;
        assert!(matches!(second.outcome, LookupOutcome::Failed(_)));

        // Valid reply succeeds and writes atomic disk cache.
        let third = lookup
            .offset_with_policy(&drive, LookupPolicy::all_online())
            .await;
        assert_eq!(third.samples, Some(667));
        assert_eq!(third.confidence, Some(90));
        assert_eq!(third.source, OffsetSource::AccurateRipDb);
        assert_eq!(third.outcome, LookupOutcome::Matched(()));
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert!(temp.path().join("drive-offsets.bin").exists());
        assert!(temp.path().join("drive-offsets.json").exists());

        // A fresh offline Lookup reads the persisted cache with zero network traffic.
        let offline = test_lookup("http://127.0.0.1:1/unused".to_owned(), base)
            .with_cache_dir(temp.path().to_path_buf());
        let cached = offline
            .offset_with_policy(&drive, LookupPolicy::offline())
            .await;
        assert_eq!(cached.samples, Some(667));
        assert_eq!(cached.confidence, Some(90));
        assert_eq!(cached.source, OffsetSource::AccurateRipDb);
        assert_eq!(cached.outcome, LookupOutcome::Matched(()));
    }

    #[tokio::test]
    async fn drive_offsets_rejects_zero_records_without_poisoning_cache() {
        let valid = make_entry(667, "Acme     - DVD+-RW X1", 90);
        let zeros = vec![0u8; DRIVE_OFFSET_RECORD_BYTES];
        let (base, seen) = serve_sequence(vec![
            (200, "application/octet-stream", zeros),
            (200, "application/octet-stream", valid),
        ]);
        let temp = tempfile::Builder::new()
            .prefix("ritornel-rip-offsets-zero-")
            .tempdir()
            .unwrap();
        let lookup = test_lookup(format!("{base}/DriveOffsets.bin"), base)
            .with_cache_dir(temp.path().to_path_buf());
        let drive = Model {
            vendor: "Acme".to_owned(),
            product: "DVD+-RW X1".to_owned(),
            revision: String::new(),
        };

        let first = lookup
            .offset_with_policy(&drive, LookupPolicy::all_online())
            .await;
        assert!(matches!(first.outcome, LookupOutcome::Failed(_)));
        assert!(!temp.path().join("drive-offsets.bin").exists());
        assert!(!temp.path().join("drive-offsets.json").exists());

        let second = lookup
            .offset_with_policy(&drive, LookupPolicy::all_online())
            .await;
        assert_eq!(second.samples, Some(667));
        assert_eq!(second.confidence, Some(90));
        assert_eq!(second.outcome, LookupOutcome::Matched(()));
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn drive_offsets_cache_refuses_orphaned_or_mismatched_binary() {
        let valid = make_entry(667, "Acme     - DVD+-RW X1", 90);
        let temp = tempfile::Builder::new()
            .prefix("ritornel-rip-offsets-orphan-")
            .tempdir()
            .unwrap();
        let drive = Model {
            vendor: "Acme".to_owned(),
            product: "DVD+-RW X1".to_owned(),
            revision: String::new(),
        };

        // Simulate an interrupted write: binary present, metadata JSON missing.
        fs::write(temp.path().join("drive-offsets.bin"), &valid).unwrap();
        let offline = test_lookup(
            "http://127.0.0.1:1/unused".to_owned(),
            "http://127.0.0.1:1/unused".to_owned(),
        )
        .with_cache_dir(temp.path().to_path_buf());
        let result = offline
            .offset_with_policy(&drive, LookupPolicy::offline())
            .await;
        assert_eq!(result.outcome, LookupOutcome::Disabled);

        // Metadata with wrong BLAKE3 hash is also rejected.
        fs::write(
            temp.path().join("drive-offsets.json"),
            r#"{"entries":1,"bytes":69,"blake3":"deadbeef","fetched_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let mismatched = offline
            .offset_with_policy(&drive, LookupPolicy::offline())
            .await;
        assert_eq!(mismatched.outcome, LookupOutcome::Disabled);
    }

    #[tokio::test]
    async fn parity_with_policy_respects_offline_and_fetches_when_online() {
        let (base, seen) = serve_sequence(vec![(200, "application/octet-stream", vec![7, 8, 9])]);
        let lookup = test_lookup(format!("{base}/offsets"), base.clone());
        let entry = ctdb::Entry {
            id: "1".to_owned(),
            confidence: 3,
            disc: 0,
            tracks: Vec::new(),
            checks: 8,
            parity: Some(format!("{base}/parity.bin")),
        };
        assert_eq!(
            lookup
                .parity_with_policy(&entry, LookupPolicy::offline())
                .await,
            LookupOutcome::Disabled
        );
        assert!(seen.lock().unwrap().is_empty());

        let fetched = lookup
            .parity_with_policy(&entry, LookupPolicy::all_online())
            .await;
        assert_eq!(fetched, LookupOutcome::Matched(vec![7, 8, 9]));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn offline_policy_disables_network_lookups() {
        let lookup = test_lookup(
            "http://127.0.0.1:1/offsets".to_owned(),
            "http://127.0.0.1:1/caa".to_owned(),
        );
        let toc = sample_toc();
        let known = lookup
            .known_with_policy(&toc, LookupPolicy::offline())
            .await;
        assert_eq!(known.ar_outcome, LookupOutcome::Disabled);
        assert_eq!(known.ctdb_outcome, LookupOutcome::Disabled);

        let drive = Model {
            vendor: "Acme".to_owned(),
            product: "CD-ROM".to_owned(),
            revision: String::new(),
        };
        let offset = lookup
            .offset_with_policy(&drive, LookupPolicy::offline())
            .await;
        assert_eq!(offset.outcome, LookupOutcome::Disabled);
    }

    #[tokio::test]
    async fn cover_for_edition_never_falls_back_to_release_group() {
        let (base, seen) = serve_sequence(vec![(404, "text/plain", Vec::new())]);
        let lookup = test_lookup(format!("{base}/offsets"), base);
        let album = Album {
            release_id: "11111111-2222-4333-8444-555555555555".to_owned(),
            group_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned()),
            has_cover: true,
            source: MetadataSource::MusicBrainz,
            ..Album::default()
        };
        let outcome = lookup
            .cover_for_edition(&album, LookupPolicy::all_online())
            .await;
        assert_eq!(outcome, LookupOutcome::NoMatch);
        let paths = seen.lock().unwrap().clone();
        assert_eq!(
            paths,
            ["/release/11111111-2222-4333-8444-555555555555/front-1200"]
        );
    }

    const MOCK_DESC: Description = Description {
        key: "musicbrainz",
        name: "MusicBrainz",
        pace: Duration::ZERO,
        concurrency: 1,
        backoff: &[],
    };

    #[derive(Debug)]
    struct MockSource {
        reply: Reply,
        details: Option<ReleaseDetails>,
    }

    impl Catalogue for MockSource {
        fn description(&self) -> &Description {
            &MOCK_DESC
        }

        fn disc(&self, disc_id: &str) -> Question {
            Question {
                kind: "disc",
                key: disc_id.to_owned(),
                includes: "artist-credits+release-groups+recordings",
            }
        }

        fn ask<'a>(
            &'a self,
            _question: &'a Question,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<Reply, SourceError>> {
            let reply = self.reply.clone();
            Box::pin(async move { Ok(reply) })
        }
    }

    impl DiscSource for MockSource {
        fn description(&self) -> &Description {
            &MOCK_DESC
        }

        fn reader_version(&self) -> u32 {
            1
        }

        fn disc_releases<'a>(
            &'a self,
            _disc_id: &'a str,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<Vec<DiscRelease>, SourceError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn close_releases<'a>(
            &'a self,
            _toc: &'a ritornel_source::Toc,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<CloseReleases, SourceError>> {
            Box::pin(async {
                Ok(CloseReleases {
                    complete: true,
                    releases: vec![DiscRelease {
                        edition: ExternalId::new(
                            "musicbrainz:release",
                            "11111111-2222-4333-8444-555555555555",
                        ),
                        album: ExternalId::new(
                            "musicbrainz:release-group",
                            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
                        ),
                        title: "Fuzzy Match".to_owned(),
                        album_title: None,
                        version_notes: Vec::new(),
                        artists: Vec::new(),
                        album_artists: Vec::new(),
                        pressing: Pressing::default(),
                        media: vec![SourceMedium {
                            is_disc: false,
                            tracks: vec![SourceTrack {
                                title: "One".to_owned(),
                                length: None,
                                kind: TrackKind::Ordinary,
                                recording: None,
                            }],
                        }],
                    }],
                })
            })
        }
    }

    impl ReleaseDetailsSource for MockSource {
        fn description(&self) -> &Description {
            &MOCK_DESC
        }

        fn release_details<'a>(
            &'a self,
            _release_id: &'a str,
            _priority: Priority,
        ) -> BoxFuture<'a, Result<Option<ReleaseDetails>, SourceError>> {
            let details = self.details.clone();
            Box::pin(async move { Ok(details) })
        }
    }

    #[tokio::test]
    async fn policy_lookups_handle_malformed_json_fuzzy_and_details() {
        let lookup = Lookup::new().unwrap();
        let toc = sample_toc();
        let mock = MockSource {
            reply: Reply {
                status: 200,
                body: "{malformed".to_owned(),
            },
            details: Some(ReleaseDetails {
                source: "musicbrainz",
                release_id: "11111111-2222-4333-8444-555555555555".to_owned(),
                group_id: None,
                title: "Detailed Album".to_owned(),
                artist: DetailCredit {
                    artists: vec![DetailArtist {
                        name: "Orla Finch".to_owned(),
                        sort_name: None,
                        join_phrase: String::new(),
                        id: None,
                    }],
                },
                date: None,
                first_date: None,
                country: None,
                barcode: None,
                status: None,
                disambiguation: None,
                packaging: None,
                primary_type: None,
                secondary_types: Vec::new(),
                labels: Vec::new(),
                genres: Vec::new(),
                has_front_cover: false,
                cover_urls: Vec::new(),
                media: vec![DetailMedium {
                    position: 1,
                    title: None,
                    format: Some("CD".to_owned()),
                    disc_ids: Vec::new(),
                    pregap: None,
                    tracks: vec![DetailTrack {
                        position: 1,
                        number: "1".to_owned(),
                        title: "Track One".to_owned(),
                        artist: DetailCredit::default(),
                        duration_ms: None,
                        recording_id: None,
                        track_id: None,
                        isrcs: Vec::new(),
                    }],
                }],
            }),
        };

        let exact = lookup
            .albums_with_policy(Some(&mock), &toc, LookupPolicy::all_online())
            .await;
        assert!(matches!(exact, LookupOutcome::Failed(_)));

        let fuzzy = lookup
            .fuzzy_albums(Some(&mock), &toc, LookupPolicy::all_online())
            .await;
        let LookupOutcome::Matched(albums) = fuzzy else {
            panic!("expected fuzzy match");
        };
        assert_eq!(albums.len(), 1);
        assert!(albums[0].approximate);

        let details = lookup
            .release_details(
                Some(&mock),
                "11111111-2222-4333-8444-555555555555",
                1,
                None,
                LookupPolicy::all_online(),
            )
            .await;
        let LookupOutcome::Matched(albums) = details else {
            panic!("expected details match");
        };
        assert_eq!(albums[0].title, "Detailed Album");
        assert!(!albums[0].approximate);

        let disabled = lookup
            .release_details(
                Some(&mock),
                "11111111-2222-4333-8444-555555555555",
                1,
                None,
                LookupPolicy {
                    musicbrainz: false,
                    ..LookupPolicy::all_online()
                },
            )
            .await;
        assert_eq!(disabled, LookupOutcome::Disabled);
    }

    #[tokio::test]
    async fn albums_with_policy_distinguishes_musicbrainz_not_found_from_route_404() {
        let lookup = Lookup::new().unwrap();
        let toc = sample_toc();

        let not_found = MockSource {
            reply: Reply {
                status: 404,
                body: r#"{"error":"Not Found"}"#.to_owned(),
            },
            details: None,
        };
        assert_eq!(
            lookup
                .albums_with_policy(Some(&not_found), &toc, LookupPolicy::all_online())
                .await,
            LookupOutcome::NoMatch
        );

        let route_error = MockSource {
            reply: Reply {
                status: 404,
                body: r#"{"error":"Unknown route"}"#.to_owned(),
            },
            details: None,
        };
        assert!(matches!(
            lookup
                .albums_with_policy(Some(&route_error), &toc, LookupPolicy::all_online())
                .await,
            LookupOutcome::Failed(_)
        ));

        let html_404 = MockSource {
            reply: Reply {
                status: 404,
                body: "<html>404 Not Found</html>".to_owned(),
            },
            details: None,
        };
        assert!(matches!(
            lookup
                .albums_with_policy(Some(&html_404), &toc, LookupPolicy::all_online())
                .await,
            LookupOutcome::Failed(_)
        ));
    }

    #[test]
    fn find_offset_entry_ignores_zero_confidence_row_in_mixed_db() {
        let mut db = Vec::new();
        // Valid row for a different drive.
        let mut valid = [0_u8; DRIVE_OFFSET_RECORD_BYTES];
        valid[0..2].copy_from_slice(&6_i16.to_le_bytes());
        valid[2..16].copy_from_slice(b"OTHER - DRIVE1");
        valid[35..37].copy_from_slice(&12_u16.to_le_bytes());
        db.extend_from_slice(&valid);
        // Zero-confidence row matching target drive.
        let mut zero_conf = [0_u8; DRIVE_OFFSET_RECORD_BYTES];
        zero_conf[0..2].copy_from_slice(&48_i16.to_le_bytes());
        zero_conf[2..16].copy_from_slice(b"ACME  - DRIVEX");
        zero_conf[35..37].copy_from_slice(&0_u16.to_le_bytes());
        db.extend_from_slice(&zero_conf);

        let target = Model {
            vendor: "ACME".to_owned(),
            product: "DRIVEX".to_owned(),
            revision: "1.0".to_owned(),
        };
        assert!(is_valid_offsets(&db));
        assert_eq!(find_offset_entry(&db, &target), None);
    }
}
