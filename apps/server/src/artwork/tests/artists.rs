//! Portraits and headers of artists: who is asked and by what, what is cut out of what
//! came, and what a listener has shown instead.

use image::{DynamicImage, Rgb, RgbImage};

use super::*;
use crate::dispatch::corrections::tests::aiff;
use crate::testing::states as states_of;

mod people;

const ARTIST: &str = "0000000a-0000-4000-8000-000000000000";
const PLAIN: [u8; 3] = [70, 90, 120];

fn png_of(picture: impl Into<DynamicImage>) -> Vec<u8> {
    let mut written = std::io::Cursor::new(Vec::new());
    let format = image::ImageFormat::Png;
    picture.into().write_to(&mut written, format).unwrap();
    written.into_inner()
}

/// A plain picture with drawn faces, each 240 by 320 pixels around its middle.
fn drawn(width: u32, height: u32, middles: &[(f32, f32)]) -> Vec<u8> {
    const DARK: [u8; 3] = [50, 35, 30];
    // Each part's place from the middle, its radii and its colour, the top one first.
    const PARTS: [([f32; 4], [u8; 3]); 10] = [
        ([-10.0, 50.0, 5.0, 4.0], DARK),
        ([10.0, 50.0, 5.0, 4.0], DARK),
        ([0.0, 35.0, 14.0, 22.0], [197, 151, 123]),
        ([0.0, 95.0, 38.0, 11.0], [170, 70, 70]),
        ([-50.0, -25.0, 10.0, 10.0], DARK),
        ([50.0, -25.0, 10.0, 10.0], DARK),
        ([-50.0, -25.0, 24.0, 11.0], [245, 245, 245]),
        ([50.0, -25.0, 24.0, 11.0], [245, 245, 245]),
        ([0.0, 0.0, 120.0, 160.0], [224, 172, 140]),
        ([0.0, -50.0, 150.0, 180.0], DARK),
    ];
    png_of(RgbImage::from_fn(width, height, |x, y| {
        let part = middles.iter().find_map(|(middle_x, middle_y)| {
            PARTS.iter().find(|([left, top, across, down], _)| {
                let x = (x as f32 - middle_x - left) / across;
                let y = (y as f32 - middle_y - top) / down;
                x * x + y * y <= 1.0
            })
        });
        Rgb(part.map_or(PLAIN, |(_, colour)| *colour))
    }))
}

/// One face, far from the middle.
fn face() -> Vec<u8> {
    drawn(1500, 900, &[(1000.0, 400.0)])
}

/// A plain square of this size.
fn square(side: u32, colour: [u8; 3]) -> Vec<u8> {
    png_of(RgbImage::from_pixel(side, side, Rgb(colour)))
}

const OLD_CREDIT: &str =
    "User:Wren (talk) at https://wren.example/a_(b) — CC BY 4.0 (Wikimedia Commons)";
const CLEANED: &str = "Wren — CC BY 4.0 (Wikimedia Commons)";

/// An album whose files name this artist, with this ID if there is one.
fn write_by(music: &Path, album: &str, artist: &str, mbid: Option<&str>) {
    let folder = music.join(album);
    std::fs::create_dir_all(&folder).unwrap();
    let ids = ["Artist", "Album Artist"].map(|of| {
        let mbid = mbid.unwrap_or_default();
        format!("MusicBrainz {of} Id\0{mbid}")
    });
    let mut tags = vec![
        ("TIT2", "A Song"),
        ("TPE1", artist),
        ("TPE2", artist),
        ("TALB", album),
    ];
    if mbid.is_some() {
        tags.extend(ids.iter().map(|id| ("TXXX", id.as_str())));
    }
    let seed = album.bytes().map(u32::from).sum();
    std::fs::write(folder.join("1.aiff"), aiff(75, seed, &tags)).unwrap();
}

impl Fakes {
    /// Has MusicBrainz say what this artist is, with links to these.
    fn is_a(&self, kind: Value, wikidata: Option<&str>, discogs: Option<u64>) {
        self.knows(ARTIST, kind, wikidata, discogs);
    }

    /// The same of the artist with this ID.
    fn knows(&self, id: &str, kind: Value, wikidata: Option<&str>, discogs: Option<u64>) {
        let link = |kind: &str, to: String| json!({"type": kind, "url": {"resource": to}});
        let wikidata = wikidata.map(|id| format!("https://www.wikidata.org/wiki/{id}"));
        let discogs = discogs.map(|id| format!("https://www.discogs.com/artist/{id}"));
        let links = wikidata.map(|to| link("wikidata", to)).into_iter();
        let links: Vec<_> = links.chain(discogs.map(|to| link("discogs", to))).collect();
        let artist = json!({"id": id, "type": kind, "relations": links});
        self.musicbrainz.reply(id, 200, &artist.to_string());
    }

    /// Has Fanart.tv list these portraits and headers.
    fn has_fanart(&self, portraits: &[Vec<u8>], headers: &[Vec<u8>]) {
        let listed = |kind: &str, files: &[Vec<u8>]| -> Vec<Value> {
            let files = files.iter().enumerate().map(|(at, file)| {
                let path = format!("{kind}/{at}.png");
                self.fanarttv.reply(path.clone(), 200, &[], file);
                let url = format!("{}{path}", self.fanarttv.base_url());
                json!({"id": at.to_string(), "url": url, "likes": "0"})
            });
            files.collect()
        };
        let reply = json!({"artistthumb": listed("thumb", portraits),
            "artistbackground": listed("background", headers)});
        let path = format!("music/{ARTIST}");
        self.fanarttv.reply(path, 200, &JSON, reply.to_string());
    }

    /// Has TheAudioDB tell of this portrait.
    fn has_audiodb(&self, portrait: &[u8]) {
        self.theaudiodb
            .reply("images/thumb.png".to_owned(), 200, &[], portrait);
        let url = format!("{}images/thumb.png", self.theaudiodb.base_url());
        let reply = json!({"artists": [{"strArtistThumb": url}]}).to_string();
        self.theaudiodb
            .reply("artist".to_owned(), 200, &JSON, reply);
    }

    /// Has Wikimedia Commons one file of this size for every item.
    fn has_commons(&self, (width, height): (u32, u32), file: &[u8]) {
        let claims = json!({"claims": {"P18": [{"rank": "normal", "mainsnak":
            {"snaktype": "value", "datavalue": {"value": "Wren.png"}}}]}});
        let claims = claims.to_string();
        self.wikimedia
            .reply("claims".to_owned(), 200, &JSON, claims);
        self.wikimedia.reply("wren.png".to_owned(), 200, &[], file);
        let info = json!({"width": width, "height": height, "mime": "image/png",
            "url": format!("{}wren.png", self.wikimedia.base_url()),
            "descriptionurl": "https://commons.example/File:Wren.png",
            "extmetadata": {"Artist": {"value": "Ada Quill"},
                "LicenseShortName": {"value": "CC BY 4.0"}}});
        let file = json!({"query": {"pages": [{"title": "File:Wren.png", "imageinfo": [info]}]}});
        self.wikimedia
            .reply("file".to_owned(), 200, &JSON, file.to_string());
    }

    /// How often each was asked anything: MusicBrainz about artists, Fanart.tv,
    /// TheAudioDB, Wikimedia Commons and Discogs.
    fn asked_about_artists(&self) -> [usize; 5] {
        let seen = self.musicbrainz.seen();
        let of_artists = seen.iter().filter(|seen| seen.path.contains("/artist/"));
        [
            of_artists.count(),
            self.fanarttv.seen().len(),
            self.theaudiodb.seen().len(),
            self.wikimedia.seen().len(),
            self.discogs.seen().len(),
        ]
    }
}

/// A library of one album by one artist, with this ID.
fn by_artist(fakes: Fakes, mbid: Option<&str>) -> Rig {
    Rig::over(fakes, ON, "", |music| {
        write_by(music, "Low Tide", "Wren Calloway", mbid);
    })
}

async fn started(fakes: Fakes) -> Rig {
    let mut rig = by_artist(fakes, Some(ARTIST));
    rig.start();
    rig.settled().await;
    rig
}

impl Rig {
    /// The page of the only artist, without anybody looking at it.
    fn artist(&self) -> ritornel_contract::ArtistPage {
        let artists = self.call("artists.list", json!({}));
        let id: ritornel_contract::ArtistId =
            serde_json::from_value(artists["items"][0]["artistId"].clone()).unwrap();
        let page = self
            .core
            .with_library(|_, library| library.artist_page(id.into()).unwrap());
        page.unwrap().unwrap()
    }

    /// The portrait, as clients are served it at this size.
    async fn portrait(&self, size: u32) -> Option<RgbImage> {
        let page = self.artist();
        let art = page.artist.image_id.filter(|_| page.artist.portrait)?;
        self.served(art.into(), size).await
    }

    async fn header(&self, size: u32) -> Option<RgbImage> {
        self.served(self.artist().header_image_id?.into(), size)
            .await
    }

    async fn served(&self, art: Id, size: u32) -> Option<RgbImage> {
        let jpeg = self.core.cover(art, size).await.ok()?;
        Some(image::load_from_memory(&jpeg).unwrap().to_rgb8())
    }

    /// The colour in the middle of the portrait.
    async fn middle(&self) -> Option<[u8; 3]> {
        let portrait = self.portrait(64).await?;
        Some(
            portrait
                .get_pixel(portrait.width() / 2, portrait.height() / 2)
                .0,
        )
    }

    /// Has every picture be from Wikimedia Commons, credited as it was stored once.
    fn has_old_commons_credits(&self) {
        let request = ritornel_engine::WriteRequest {
            method: "test.old_credits",
            command: None,
            client: None,
        };
        let request = request.scoped(
            ritornel_engine::WriteScope::NonCatalog,
            ritornel_engine::InvalidationSet::NONE,
        );
        let write = |library: &LibraryStore| {
            library.write(request, |write| {
                for table in ["artwork_offer", "artwork_display"] {
                    let sql =
                        format!("UPDATE {table} SET credit_line = ?1 WHERE source = 'wikimedia'");
                    assert!(write.connection().execute(&sql, [OLD_CREDIT])? > 0);
                }
                Ok(String::new())
            })
        };
        let written = self.core.with_library(|_, library| write(library));
        written.unwrap().unwrap();
    }

    fn artist_offers(&self, kind: &str) -> Value {
        let id = self.artist().artist.artist_id;
        let subject = json!({"type": kind, "artistId": id});
        self.call("artwork.offers", json!({ "subject": subject }))
    }

    /// Has everybody asked for pictures of this kind, and waits for them.
    async fn looked_at(&self, kind: &str) -> Value {
        let target = self.artist_offers(kind)["target"].clone();
        let command = CommandId::from(self.core.new_id().unwrap());
        self.call(
            "artwork.look",
            json!({"commandId": command, "target": target}),
        );
        until("looked", || {
            let offers = self.artist_offers(kind);
            let mut keys = offers["keys"].as_array().unwrap().iter();
            offers["pickState"] != "asking" && !keys.any(|key| key["state"] == "asking")
        })
        .await;
        self.artist_offers(kind)
    }

    fn chooses_for(&self, kind: &str, choice: Value) -> Value {
        let seen = self.artist_offers(kind);
        let command = CommandId::from(self.core.new_id().unwrap());
        let params = json!({"commandId": command, "target": seen["target"],
            "seen": seen["seen"], "choice": choice});
        self.call("artwork.choose", params)["decisionId"].clone()
    }

    fn undoes_choice(&self, decision: &Value) {
        let command = CommandId::from(self.core.new_id().unwrap());
        let params = json!({"commandId": command, "decisionId": decision});
        self.call("artwork.undo", params);
    }

    /// How wide and high the pictures are that show for artists.
    fn sizes(&self, kind: &str) -> Vec<String> {
        self.rows(&format!(
            "SELECT p.width || ' x ' || p.height FROM artwork_display d
             JOIN image p ON p.id = d.image_id WHERE d.subject_kind = '{kind}'"
        ))
    }

    /// Has MusicBrainz have said what the artist links to a month ago and a day.
    async fn outdates_links(&mut self) {
        self.stop().await;
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let sql = "UPDATE credit_document SET fetched_at_ms = fetched_at_ms - 31 * 86400000
                   WHERE scheme = 'musicbrainz:artist'";
        assert_eq!(db.execute(sql, []).unwrap(), 1);
        drop(db);
        self.reopen(ON, "").await;
    }

    /// Has the cache lose every picture, and the library what every source said, and opens it
    /// again.
    async fn lose_pictures_and_offers(&mut self) {
        self.lose_pictures().await;
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        db.execute("DELETE FROM artwork_lookup", []).unwrap();
        drop(db);
        self.reopen(ON, "").await;
        self.core
            .with_library(|server, library| {
                let covers = self.core.covers();
                covers.reconcile_displayed_artwork(library, server).unwrap();
            })
            .unwrap();
    }

    /// Picks the picture of this source, which is not downloaded yet.
    fn picks_pending(&self, kind: &str, source: &str) -> Value {
        let offers = self.artist_offers(kind);
        let mut tiles = offers["tiles"].as_array().unwrap().iter();
        let tile = tiles.find(|tile| tile["sources"][0]["key"] == source);
        let tile = tile.unwrap();
        assert!(tile["imageId"].is_null(), "{tile}");
        self.chooses_for(kind, json!({"type": "tile", "tileId": tile["tileId"]}))
    }

    /// Whether clients were told since this was last asked that the counts of the
    /// lookups changed.
    fn told_of_counts(&self) -> bool {
        self.session.drain().into_iter().any(|frame| {
            let Frame::Notification(event) = frame else {
                return false;
            };
            let event = event.params.map(serde_json::from_value);
            matches!(event, Some(Ok(Event::Providers)))
        })
    }

    /// Puts this picture of the artist in a picture folder, and imports that.
    fn imports(&self, portrait: &[u8]) {
        let folder = self.scratch.path().join("pictures");
        let of = folder.join(ARTIST);
        std::fs::create_dir_all(&of).unwrap();
        std::fs::write(folder.join("index.json"), r#"{"format": 1}"#).unwrap();
        std::fs::write(of.join("own.png"), portrait).unwrap();
        let manifest =
            json!({"format": 1, "files": [], "chosen": {"portrait": {"file": "own.png"}}});
        std::fs::write(of.join("manifest.json"), manifest.to_string()).unwrap();
        self.imports_folder();
    }

    /// Imports the picture folder as it is.
    fn imports_folder(&self) -> Value {
        let folder = self.scratch.path().join("pictures");
        let command = CommandId::from(self.core.new_id().unwrap());
        let path = folder.canonicalize().unwrap();
        let params = json!({"commandId": command, "name": "pictures", "path": path});
        self.call("images.import", params)
    }
}

fn states(offers: &Value) -> Vec<(&str, &str)> {
    let keys = offers["keys"].as_array().unwrap().iter();
    keys.map(|key| {
        (
            key["source"].as_str().unwrap(),
            key["state"].as_str().unwrap(),
        )
    })
    .collect()
}

mod crops {
    use super::*;

    /// MusicBrainz does not say what they are, and the picture has a face.
    #[tokio::test]
    async fn portrait_is_centred_on_the_only_face() {
        let fakes = Fakes::start();
        fakes.is_a(json!(null), None, None);
        fakes.has_fanart(&[face()], &[]);
        let mut rig = started(fakes).await;
        // The middle of the whole picture is plain.
        assert!(!is_near(rig.middle().await, PLAIN));
        let crop = rig.sizes("artist_portrait").remove(0);
        let (width, height) = crop.split_once(" x ").unwrap();
        assert_eq!(width, height);
        assert!(width.parse::<u32>().unwrap() < 900, "{crop}");
        // The offer keeps the size of what it was cut from.
        let of_offer = "SELECT width || ' x ' || height FROM artwork_offer";
        assert_eq!(rig.rows(of_offer), ["1500 x 900"]);
        let source = rig.artist().portrait_source.unwrap();
        let said = (source.source.as_str(), source.credit.as_deref());
        assert_eq!(said, ("fanarttv", None));
        rig.stop().await;
    }

    #[tokio::test]
    async fn group_square_follows_both_members_to_the_right() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        let band = drawn(1500, 900, &[(800.0, 450.0), (1250.0, 450.0)]);
        fakes.has_fanart(&[band], &[]);
        let mut rig = started(fakes).await;
        assert_eq!(rig.sizes("artist_portrait"), ["900 x 900"]);
        assert!(is_near(rig.middle().await, PLAIN));
        let portrait = rig.portrait(1024).await.unwrap();
        assert_eq!(portrait.dimensions(), (900, 900));
        for x in [225, 675] {
            assert!(!is_near(Some(portrait.get_pixel(x, 450).0), PLAIN));
        }
        rig.stop().await;
    }

    #[tokio::test]
    async fn one_visible_member_keeps_the_group_square() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[face()], &[]);
        let mut rig = started(fakes).await;
        assert_eq!(rig.sizes("artist_portrait"), ["900 x 900"]);
        assert!(!is_near(rig.middle().await, PLAIN));
        rig.stop().await;
    }

    #[tokio::test]
    async fn group_with_no_faces_keeps_the_centre_of_a_tall_picture() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        let photo = RgbImage::from_fn(400, 1000, |_, y| {
            Rgb(if (300..700).contains(&y) { GREEN } else { RED })
        });
        fakes.has_fanart(&[png_of(photo)], &[]);
        let mut rig = started(fakes).await;
        let portrait = rig.portrait(512).await.unwrap();
        assert_eq!(portrait.dimensions(), (400, 400));
        for y in [5, 200, 394] {
            assert!(is_near(Some(portrait.get_pixel(200, y).0), GREEN));
        }
        rig.stop().await;
    }

    #[tokio::test]
    async fn person_skips_a_blank_portrait_for_a_face() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), None, None);
        fakes.has_fanart(&[square(900, RED), face()], &[]);
        let mut rig = started(fakes).await;
        let status = rig.rows("SELECT status FROM artwork_offer ORDER BY source_order");
        assert_eq!(status, ["dropped", "stored"]);
        assert!(rig.artist().artist.portrait);
        rig.stop().await;
    }

    #[tokio::test]
    async fn header_follows_a_low_face() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), None, None);
        fakes.has_fanart(&[], &[drawn(1500, 1200, &[(750.0, 920.0)])]);
        let mut rig = started(fakes).await;
        let band = rig.header(2048).await.unwrap();
        assert_eq!(band.dimensions(), (1500, 500));
        assert!(!is_near(Some(band.get_pixel(750, 250).0), PLAIN));
        rig.stop().await;
    }

    #[tokio::test]
    async fn small_crops_are_only_for_the_chooser() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(
            &[square(111, RED), square(112, GREEN)],
            &[square(333, BLUE), square(336, GREEN)],
        );
        let mut rig = started(fakes).await;
        for (kind, automatic, manual) in [
            ("artist_portrait", "112 x 112", "111 x 111"),
            ("artist_header", "336 x 112", "333 x 111"),
        ] {
            assert_eq!(rig.sizes(kind), [automatic]);
            let offers = rig.artist_offers(kind);
            let tile = &offers["tiles"][0]["tileId"];
            let decision = rig.chooses_for(kind, json!({"type":"tile","tileId":tile}));
            assert_eq!(rig.sizes(kind), [manual]);
            rig.undoes_choice(&decision);
            assert_eq!(rig.sizes(kind), [automatic]);
        }
        rig.stop().await;
    }

    /// Install an earlier crop through the normal cache and display writes.
    pub(super) fn show_old(rig: &Rig, of: ArtworkOf, format: image::ImageFormat) -> Id {
        use ritornel_engine::covers::FetchedPicture;

        let covers = rig.core.covers();
        rig.core
            .with_library(|server, library| {
                let record = library.artwork_record(of).unwrap().unwrap();
                let answer = record
                    .answers
                    .iter()
                    .find(|a| a.by.source == "fanarttv")
                    .unwrap();
                let id = OfferId {
                    of,
                    by: answer.by.clone(),
                    reference: answer.offers[0].offer.reference.clone(),
                };
                let width = if of.role() == ArtworkRole::Header {
                    480
                } else {
                    160
                };
                let crop = DynamicImage::ImageRgb8(RgbImage::from_pixel(width, 160, Rgb(RED)));
                let mut file = std::io::Cursor::new(Vec::new());
                crop.write_to(&mut file, format).unwrap();
                let old =
                    FetchedPicture::cut_out(file.get_ref(), &crop, (1500, 900), "ritornel-crop 1")
                        .unwrap();
                assert_eq!(image::guess_format(old.bytes()).unwrap(), format);
                let image = covers
                    .store_fetched_picture(library, server, &record.of, id.clone(), &old)
                    .unwrap()
                    .unwrap();
                assert!(covers.show_fetched_picture(library, server, id).unwrap());
                image
            })
            .unwrap()
    }

    #[tokio::test]
    async fn refresh_keeps_old_crops_through_outage_and_offline_restart() {
        assert_eq!(ritornel_crop::CROP_RULE_VERSION, 2);
        for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg] {
            let fakes = Fakes::start();
            fakes.is_a(json!("Group"), None, None);
            fakes.has_fanart(&[face()], &[square(900, GREEN)]);
            for path in ["thumb/0.png", "background/0.png"] {
                fakes.fanarttv.reply(path.to_owned(), 503, &[], "");
            }
            let mut rig = started(fakes).await;
            let artist = rig.artist().artist.artist_id.into();
            let portrait = show_old(&rig, ArtworkOf::Portrait(artist), format);
            let header = show_old(&rig, ArtworkOf::Header(artist), format);
            let displayed = |rig: &Rig| {
                let page = rig.artist();
                (
                    page.artist.image_id.map(Id::from),
                    page.header_image_id.map(Id::from),
                )
            };
            let old = (Some(portrait), Some(header));
            let seen = rig.fakes.fanarttv.seen().len();
            rig.reopen(ON, "").await;
            assert_eq!(displayed(&rig), old);
            rig.start();
            rig.settled().await;
            let requests = rig.fakes.fanarttv.seen();
            for path in ["thumb/0.png", "background/0.png"] {
                assert!(
                    requests[seen..].iter().any(|r| r.path.contains(path)),
                    "{path}"
                );
            }
            assert_eq!(displayed(&rig), old);
            rig.reopen(OFF, "").await;
            assert_eq!(displayed(&rig), old);
            assert!(is_near(rig.middle().await, RED));
            assert_eq!(rig.header(2048).await.unwrap().dimensions(), (480, 160));

            rig.fakes.has_fanart(&[face()], &[square(900, GREEN)]);
            rig.reopen(ON, "").await;
            assert_eq!(displayed(&rig), old);
            rig.start();
            rig.settled().await;
            let current = displayed(&rig);
            assert_ne!(current.0, old.0);
            assert_ne!(current.1, old.1);
            assert_eq!(rig.sizes("artist_portrait"), ["900 x 900"]);
            assert_eq!(rig.sizes("artist_header"), ["900 x 300"]);
            rig.reopen(ON, "").await;
            assert_eq!(displayed(&rig), current);
            assert_eq!(rig.rows("SELECT count(*) || '' FROM image"), ["2"]);
        }
    }

    #[tokio::test]
    async fn old_crop_survives_a_missing_original_until_a_new_one_is_evaluated() {
        for (kind, side, status) in [("Person", 400, "dropped"), ("Group", 111, "stored")] {
            let fakes = Fakes::start();
            fakes.is_a(json!(kind), None, None);
            fakes.has_fanart(&[square(side, RED), face()], &[]);
            let path = "thumb/0.png".to_owned();
            fakes.fanarttv.reply(path.clone(), 503, &[], "");
            let mut rig = started(fakes).await;
            let artist = rig.artist().artist.artist_id.into();
            let of = ArtworkOf::Portrait(artist);
            let old = show_old(&rig, of, image::ImageFormat::Png);
            rig.fakes.fanarttv.reply(path.clone(), 404, &[], "");
            let requests = |rig: &Rig| {
                rig.fakes
                    .fanarttv
                    .seen()
                    .iter()
                    .filter(|r| r.path.contains(&path))
                    .count()
            };
            let before = requests(&rig);
            rig.reopen(ON, "").await;
            rig.start();
            rig.settled().await;
            assert_eq!(rig.artist().artist.image_id.map(Id::from), Some(old));
            let after = requests(&rig);
            assert!(after > before);
            rig.fakes
                .fanarttv
                .reply(path.clone(), 200, &[], square(side, RED));
            rig.pass_time(HOUR + Duration::from_secs(60)).await;
            rig.settled().await;
            assert_eq!(requests(&rig), after);
            assert_eq!(rig.artist().artist.image_id.map(Id::from), Some(old));
            rig.reopen(ON, "").await;
            rig.start();
            rig.settled().await;
            assert!(requests(&rig) > after);
            assert_eq!(
                rig.rows("SELECT status FROM artwork_offer ORDER BY source_order"),
                [status, "stored"]
            );
            assert!(rig.artist().artist.portrait);
            assert_ne!(rig.artist().artist.image_id.map(Id::from), Some(old));
            assert!(!is_near(rig.middle().await, RED));
            rig.stop().await;
        }
    }

    #[tokio::test]
    async fn picked_old_crop_keeps_its_bytes() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[face()], &[]);
        fakes.fanarttv.reply("thumb/0.png".to_owned(), 503, &[], "");
        let mut rig = started(fakes).await;
        let of = ArtworkOf::Portrait(rig.artist().artist.artist_id.into());
        let old = show_old(&rig, of, image::ImageFormat::Jpeg);
        let kind = "artist_portrait";
        let tile = rig.artist_offers(kind)["tiles"][0]["tileId"].clone();
        rig.chooses_for(kind, json!({"type":"tile","tileId":tile}));
        rig.fakes.has_fanart(&[face()], &[]);
        rig.reopen(ON, "").await;
        rig.start();
        rig.settled().await;
        assert_eq!(rig.artist_offers(kind)["inForce"], "picked");
        assert_eq!(rig.artist().artist.image_id.map(Id::from), Some(old));
        assert!(is_near(rig.middle().await, RED));
        rig.stop().await;
    }

    /// A camera writes the picture as its sensor lies, and says how to turn it.
    #[tokio::test]
    async fn picture_is_turned_before_it_is_cut() {
        use image::ImageEncoder;

        // Its only entry says that the top row is on the right.
        let mut exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend([6, 0, 0, 0, 0, 0, 0, 0]);
        let mut turned = Vec::new();
        let mut jpeg = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut turned, 95);
        jpeg.set_exif_metadata(exif).unwrap();
        let upright = image::load_from_memory(&face()).unwrap();
        upright.rotate270().write_with_encoder(jpeg).unwrap();
        let fakes = Fakes::start();
        fakes.is_a(json!(null), None, None);
        fakes.has_fanart(&[turned.clone()], &[turned]);
        let mut rig = started(fakes).await;
        // Not one found on its side, nor the middle.
        assert!(!is_near(rig.middle().await, PLAIN));
        assert_eq!(rig.sizes("artist_header"), ["1500 x 500"]);
        let sizes = rig.rows("SELECT width || ' x ' || height FROM artwork_offer");
        assert_eq!(sizes, ["1500 x 900"; 2]);
        rig.stop().await;
    }

    /// A logo can stand for a group.
    #[tokio::test]
    async fn picture_without_a_face_needs_a_group() {
        for (kind, shows) in [
            (json!(null), false),
            (json!("Character"), false),
            (json!("Person"), false),
            (json!("Orchestra"), true),
        ] {
            let fakes = Fakes::start();
            fakes.is_a(kind.clone(), None, None);
            fakes.has_fanart(&[square(300, RED)], &[]);
            let mut rig = started(fakes).await;
            assert_eq!(rig.artist().artist.portrait, shows, "{kind}");
            let status = if shows { "stored" } else { "dropped" };
            assert_eq!(rig.rows("SELECT status FROM artwork_offer"), [status]);
            rig.stop().await;
        }
    }

    /// 1,920 by 1,080 makes 1,920 by 640, from the 44th row on.
    #[tokio::test]
    async fn header_is_a_band_cut_a_tenth_down() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), None, None);
        let rows = RgbImage::from_fn(1920, 1080, |_, y| match y {
            0..44 => Rgb(RED),
            44..684 => Rgb(GREEN),
            _ => Rgb(BLUE),
        });
        fakes.has_fanart(&[], &[png_of(rows)]);
        let mut rig = started(fakes).await;
        let header = rig.header(2048).await.unwrap();
        assert_eq!(header.dimensions(), (1920, 640));
        for y in [2, 320, 637] {
            assert!(is_near(Some(header.get_pixel(960, y).0), GREEN), "{y}");
        }
        assert_eq!(rig.header(1024).await.unwrap().dimensions(), (1024, 341));
        assert_eq!(rig.artist().header_source.unwrap().source, "fanarttv");
        assert!(!rig.artist().artist.portrait);
        rig.stop().await;
    }

    #[test]
    fn crop_says_which_rule_cut_it() {
        let cropper = crop::Cropper::default();
        let mut jpeg = std::io::Cursor::new(Vec::new());
        let picture = RgbImage::from_pixel(900, 600, Rgb(RED));
        picture
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        for file in [square(900, RED), jpeg.into_inner()] {
            let cut = cropper.cut(file.clone(), ArtworkRole::Header, SubjectKind::Unknown);
            let cut = cut.unwrap().unwrap().picture;
            let version = format!("ritornel-crop {}", ritornel_crop::CROP_RULE_VERSION);
            let has = |bytes: &[u8]| {
                let mut parts = bytes.windows(version.len());
                parts.any(|part| part == version.as_bytes())
            };
            assert!(has(cut.bytes()));
            assert!(!has(&file));
            // It is of the format that it came in.
            let format = |bytes: &[u8]| image::guess_format(bytes).unwrap();
            assert_eq!(format(cut.bytes()), format(&file));
        }
    }
}

mod order {
    use super::*;

    #[tokio::test]
    async fn larger_of_two_portraits_shows() {
        for (fanart, audiodb, shows) in [(400, 500, GREEN), (500, 400, RED), (400, 400, RED)] {
            let fakes = Fakes::start();
            fakes.is_a(json!("Group"), None, None);
            fakes.has_fanart(&[square(fanart, RED)], &[]);
            fakes.has_audiodb(&square(audiodb, GREEN));
            let mut rig = started(fakes).await;
            assert!(is_near(rig.middle().await, shows), "{fanart} and {audiodb}");
            rig.stop().await;
        }
    }

    #[tokio::test]
    async fn larger_crop_wins_over_a_larger_original() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        let wide = RgbImage::from_pixel(1400, 300, Rgb(RED));
        fakes.has_fanart(&[png_of(wide)], &[]);
        fakes.has_audiodb(&square(500, GREEN));
        let mut rig = started(fakes).await;
        assert_eq!(rig.sizes("artist_portrait"), ["500 x 500"]);
        assert_eq!(rig.artist().portrait_source.unwrap().source, "theaudiodb");
        assert!(is_near(rig.middle().await, GREEN));
        rig.stop().await;
    }

    /// One of the two cannot say. The other's picture shows for now, and nobody after
    /// them is asked.
    #[tokio::test]
    async fn one_portrait_shows_while_the_other_is_waited_for() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), Some("Q42"), None);
        fakes.has_fanart(&[square(400, RED)], &[]);
        fakes
            .theaudiodb
            .reply("artist".to_owned(), 503, &JSON, "{}");
        let mut rig = started(fakes).await;
        assert!(is_near(rig.middle().await, RED));
        assert_eq!(rig.fakes.wikimedia.seen().len(), 0);
        rig.fakes.has_audiodb(&square(500, GREEN));
        rig.pass_time(HOUR + Duration::from_secs(60)).await;
        rig.settled().await;
        assert!(is_near(rig.middle().await, GREEN));
        rig.stop().await;
    }

    /// Neither asks for a line beside each picture.
    #[tokio::test]
    async fn fanart_and_audiodb_are_credited_by_name_alone() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(400, RED)], &[]);
        fakes.has_audiodb(&square(500, GREEN));
        let mut rig = started(fakes).await;
        let offers = rig.looked_at("artist_portrait").await;
        let tiles = offers["tiles"].as_array().unwrap().iter();
        let sources: Vec<_> = tiles.map(|tile| tile["sources"].clone()).collect();
        let named =
            |key: &str, name: &str| json!([{"key": key, "name": name, "editionUnsure": false}]);
        let expected = [
            named("theaudiodb", "TheAudioDB"),
            named("fanarttv", "Fanart.tv"),
        ];
        assert_eq!(sources, expected);
        let shown = rig.artist().portrait_source.unwrap();
        assert_eq!((shown.credit, shown.credit_url), (None, None));
        rig.stop().await;
    }

    #[tokio::test]
    async fn commons_is_asked_by_the_link_and_credited() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), Some("Q42"), None);
        fakes.has_commons((1300, 900), &drawn(1300, 900, &[]));
        let mut rig = started(fakes).await;
        let page = rig.artist();
        for source in [page.portrait_source, page.header_source] {
            let source = source.unwrap();
            assert_eq!(source.source, "wikimedia");
            assert!(source.credit.unwrap().contains("Ada Quill"));
            let link = source.credit_url.unwrap();
            assert_eq!(link, "https://commons.example/File:Wren.png");
        }
        assert_eq!(rig.sizes("artist_header"), ["1300 x 433"]);
        rig.stop().await;
    }

    #[tokio::test]
    async fn stored_commons_credit_is_cleaned() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), Some("Q42"), None);
        fakes.has_commons((1300, 900), &drawn(1300, 900, &[]));
        let mut rig = started(fakes).await;
        rig.has_old_commons_credits();
        let id = rig.artist().artist.artist_id;
        let page = rig.call("artists.get", json!({ "artistId": id }));
        let offers = rig.artist_offers("artist_portrait");
        let offered = &offers["tiles"][0]["sources"][0];
        for source in [&page["portraitSource"], &page["headerSource"], offered] {
            assert_eq!(source["credit"], CLEANED);
        }
        rig.stop().await;
    }

    #[tokio::test]
    async fn discogs_comes_last_and_has_portraits_alone() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, Some(72));
        fakes.discogs.file("wren.png", 200, &square(300, BLUE));
        let uri = format!("{}wren.png", fakes.discogs.base_url());
        let artist = json!({"id": 72, "images": [
            {"type": "primary", "uri": uri, "width": 300, "height": 300}]});
        fakes.discogs.artist(72, 200, &artist.to_string());
        let mut rig = started(fakes).await;
        assert!(is_near(rig.middle().await, BLUE));
        assert_eq!(rig.artist().header_image_id, None);
        let source = rig.artist().portrait_source.unwrap();
        assert_eq!(source.credit.as_deref(), Some("Data provided by Discogs"));
        let link = "https://www.discogs.com/artist/72";
        assert_eq!(source.credit_url.as_deref(), Some(link));
        // The token goes with the question and not with the picture.
        let seen = rig.fakes.discogs.seen();
        let sent: Vec<_> = seen.iter().map(|of| !of.authorization.is_empty()).collect();
        assert_eq!(sent, [true, false]);
        rig.stop().await;
    }
}

mod asking {
    use super::*;

    #[tokio::test]
    async fn artist_without_an_id_is_asked_about_nowhere() {
        let mut rig = by_artist(Fakes::start(), None);
        rig.start();
        rig.settled().await;
        rig.call(
            "artists.get",
            json!({"artistId": rig.artist().artist.artist_id}),
        );
        let offers = rig.looked_at("artist_portrait").await;
        assert_eq!(
            (&offers["keys"], &offers["tiles"]),
            (&json!([]), &json!([]))
        );
        rig.settled().await;
        assert_eq!(rig.fakes.asked_about_artists(), [0; 5]);
        for measure in ["portraits", "headers"] {
            assert_eq!(states_of(&rig.coverage(measure)), "blocked 1");
        }
        rig.stop().await;
    }

    /// What failed by the IDs of before holds nothing back, neither once two artists are one
    /// nor once they are two again.
    #[tokio::test]
    async fn joined_artist_is_asked_for_by_all_of_their_ids() {
        let other = release_id(77);
        let mut rig = Rig::over(Fakes::start(), ON, "", |music| {
            write_by(music, "Low Tide", "Wren Calloway", Some(ARTIST));
            write_by(music, "High Tide", "Wren C.", Some(&other));
        });
        let db = rusqlite::Connection::open(rig.scratch.path().join("data/library.db")).unwrap();
        let artist = |mbid: &str| {
            let of = "SELECT a.id, a.public_uuid FROM artist a JOIN artist_key k
                      ON k.artist_id = a.id WHERE k.key_value = ?1";
            let row =
                |row: &rusqlite::Row<'_>| Ok((row.get::<_, i64>(0)?, Id::from_bytes(row.get(1)?)));
            db.query_row(of, [mbid], row).unwrap()
        };
        let ((stays, id), (goes, _)) = (artist(ARTIST), artist(&other));
        let needed = |rig: &Rig| {
            let of = ArtworkOf::Portrait(id);
            let record = rig
                .core
                .with_library(|_, library| library.artwork_record(of));
            let wanted = Wanted::new(record.unwrap().unwrap().unwrap());
            let need = wanted.need("musicbrainz", Operation::Links, &[]);
            (wanted.record.ids.len(), need)
        };
        let waits = |rig: &Rig, need| rig.core.reconciler().attempts.until(need).is_some();
        let fail = async |rig: &Rig, need: &Need| {
            let attempts = &rig.core.reconciler().attempts;
            attempts.failed(&rig.core, need, "timeout".to_owned()).await;
        };
        let (ids, alone) = needed(&rig);
        assert_eq!(ids, 1);
        fail(&rig, &alone).await;
        db.execute(
            "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES (?1, 'artist', ?2, 1)",
            [goes, stays],
        )
        .unwrap();
        let (ids, joined) = needed(&rig);
        assert_eq!(ids, 2);
        assert_ne!(joined, alone);
        assert!(!waits(&rig, &joined));
        fail(&rig, &joined).await;
        rig.open_again(ON, "");
        assert!(waits(&rig, &joined));
        db.execute("DELETE FROM entity_successor WHERE entity_id = ?1", [goes])
            .unwrap();
        // It is what failed first, and not what failed by both.
        assert_eq!(needed(&rig), (1, alone));
    }

    /// What they have stands for nobody, or is none at all.
    #[tokio::test]
    async fn artist_with_no_id_of_their_own_is_asked_about_nowhere() {
        for id in ["89ad4ac3-39f7-470e-963a-56509c546377", "no-id"] {
            let mut rig = by_artist(Fakes::start(), Some(ARTIST));
            // No scan takes the second from a file.
            let library = rig.scratch.path().join("data/library.db");
            let db = rusqlite::Connection::open(library).unwrap();
            let sql = "UPDATE artist_key SET key_value = ?1 WHERE key_kind = 'mbid'";
            assert_eq!(db.execute(sql, [id]).unwrap(), 1);
            drop(db);
            rig.start();
            rig.settled().await;
            let states = |rig: &Rig| {
                ["portraits", "headers"].map(|measure| states_of(&rig.coverage(measure)))
            };
            assert_eq!(states(&rig), ["blocked 1"; 2], "{id}");
            assert_eq!(rig.fakes.asked_about_artists(), [0; 5]);
            rig.reopen(OFF, "").await;
            assert_eq!(states(&rig), ["off 1"; 2], "{id}");
        }
    }

    /// Somebody may have added a link since.
    #[tokio::test]
    async fn outdated_links_are_asked_for_again() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        let mut rig = started(fakes).await;
        assert_eq!(rig.fakes.asked_about_artists()[0], 1);
        rig.outdates_links().await;
        rig.fakes.is_a(json!("Group"), Some("Q42"), None);
        rig.fakes.has_commons((1300, 900), &square(300, GREEN));
        // On a thread of its own, as one that waits for itself never ends.
        let core = Arc::clone(&rig.core);
        let (done, planned) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let plan = plan(&core).unwrap();
            done.send(plan.ready.values().flatten().count())
        });
        let planned = planned.recv_timeout(Duration::from_secs(60));
        // The portrait, and the header after it.
        assert_eq!(planned.expect("never planned"), 1);
        rig.start();
        rig.settled().await;
        assert_eq!(rig.fakes.asked_about_artists()[0], 2);
        assert!(is_near(rig.middle().await, GREEN));
        rig.stop().await;
    }

    /// What a version before stored of a group has no members. It stands until MusicBrainz
    /// has said more, and nobody else is asked about again.
    #[tokio::test]
    async fn only_groups_are_asked_for_their_members() {
        for (kind, asked) in [("Group", 2), ("Person", 1)] {
            let fakes = Fakes::start();
            fakes.is_a(json!(kind), None, None);
            fakes.has_fanart(&[face()], &[square(900, RED)]);
            let mut rig = started(fakes).await;
            let before = rig.portrait(64).await;
            assert!(before.is_some(), "{kind}");
            rig.stop().await;
            let db = rig.scratch.path().join("data/library.db");
            let db = rusqlite::Connection::open(db).unwrap();
            let older = format!(r#"{{"format":1,"kind":"{}"}}"#, kind.to_lowercase());
            ritornel_store::cold::register(&db).unwrap();
            let sql = "UPDATE credit_document SET document_zstd = zstd_compress(?1),
                         reader_version = 1, asked_version = 1
                       WHERE scheme = 'musicbrainz:artist'";
            assert_eq!(db.execute(sql, [older]).unwrap(), 1);
            drop(db);
            rig.reopen(ON, "").await;
            assert_eq!(rig.portrait(64).await, before, "{kind}");
            rig.start();
            rig.settled().await;
            assert_eq!(rig.fakes.asked_about_artists()[0], asked, "{kind}");
            assert_eq!(rig.portrait(64).await, before, "{kind}");
            rig.stop().await;
        }
    }

    /// What the others have is known, and may be another once it is.
    #[tokio::test]
    async fn look_goes_on_while_outdated_links_are_asked_for() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(400, RED)], &[square(900, RED)]);
        let mut rig = started(fakes).await;
        rig.outdates_links().await;
        let held = rig.fakes.musicbrainz.hold(ARTIST);
        let kind = "artist_portrait";
        let target = rig.artist_offers(kind)["target"].clone();
        let command = CommandId::from(rig.core.new_id().unwrap());
        let look = json!({"commandId": command, "target": target});
        assert_eq!(rig.call("artwork.look", look)["looking"], true);
        rig.start();
        until("asked", || rig.fakes.asked_about_artists()[0] == 2).await;
        let offers = rig.artist_offers(kind);
        rig.fakes.is_a(json!("Group"), Some("Q42"), None);
        drop(held);
        let found = states(&offers);
        assert!(!found.is_empty() && found.iter().all(|(_, state)| *state == "asking"));
        until("looked", || {
            let offers = rig.artist_offers(kind);
            states(&offers).iter().all(|(_, state)| *state != "asking")
        })
        .await;
        let offers = rig.artist_offers(kind);
        assert_eq!(states(&offers)[0], ("fanarttv", "there"));
        rig.stop().await;
    }

    /// The folder has no portrait of them any more, so one is wanted from then on.
    #[tokio::test]
    async fn portrait_that_leaves_its_folder_is_looked_for() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(300, RED)], &[]);
        let mut rig = by_artist(fakes, Some(ARTIST));
        rig.imports(&square(200, BLUE));
        rig.start();
        rig.settled().await;
        assert!(is_near(rig.middle().await, BLUE));
        std::fs::remove_dir_all(rig.scratch.path().join("pictures").join(ARTIST)).unwrap();
        let wakes = rig.core.reconciler().woken();
        assert_eq!(rig.imports_folder()["dropped"], 1);
        assert!(wakes.has_changed().unwrap());
        until("fetched", || rig.artist().portrait_source.is_some()).await;
        assert!(is_near(rig.middle().await, RED));
        rig.stop().await;
    }

    /// Nothing else looks at the library then.
    #[tokio::test]
    async fn portrait_that_leaves_its_folder_is_told_of_with_lookups_off() {
        let mut rig = Rig::over(Fakes::start(), OFF, "", |music| {
            write_by(music, "Low Tide", "Wren Calloway", Some(ARTIST));
        });
        rig.imports(&square(200, BLUE));
        rig.start();
        assert_eq!(states_of(&rig.coverage("portraits")), "local 1");
        std::fs::remove_dir_all(rig.scratch.path().join("pictures").join(ARTIST)).unwrap();
        // Whatever was to be told before.
        rig.pass_time(Duration::from_secs(60)).await;
        rig.told_of_counts();
        assert_eq!(rig.imports_folder()["dropped"], 1);
        until("told", || rig.told_of_counts()).await;
        assert_eq!(states_of(&rig.coverage("portraits")), "off 1");
        rig.stop().await;
    }

    /// Fanart.tv tells of portraits and headers in one answer.
    #[tokio::test]
    async fn each_service_is_asked_once_and_by_ids_alone() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), Some("Q42"), Some(72));
        let mut rig = started(fakes).await;
        // Discogs says that it has no such artist.
        assert_eq!(rig.fakes.asked_about_artists(), [1, 1, 1, 1, 1]);
        let fakes = &rig.fakes;
        let seen = [
            fakes.fanarttv.seen(),
            fakes.theaudiodb.seen(),
            fakes.wikimedia.seen(),
            fakes.discogs.seen(),
            fakes.musicbrainz.seen(),
        ];
        for seen in seen.iter().flatten() {
            let path = seen.path.to_lowercase();
            assert!(
                !path.contains("wren") && !path.contains("calloway"),
                "{path}"
            );
        }
        // What MusicBrainz said is kept, as is that the others have nothing.
        rig.reopen(ON, "").await;
        rig.start();
        rig.settled().await;
        assert_eq!(rig.fakes.asked_about_artists(), [1, 1, 1, 1, 1]);
        rig.stop().await;
    }

    /// Without its word nobody knows what is a portrait of them.
    #[tokio::test]
    async fn nobody_is_asked_while_musicbrainz_cannot_say() {
        let fakes = Fakes::start();
        fakes.musicbrainz.reply(ARTIST, 503, "");
        fakes.has_fanart(&[square(300, RED)], &[]);
        let mut rig = started(fakes).await;
        assert_eq!(rig.fakes.asked_about_artists()[1..], [0; 4]);
        let offers = rig.artist_offers("artist_portrait");
        assert!(states(&offers).iter().all(|(_, state)| *state == "not_now"));
        assert_eq!(states(&offers).len(), 4);
        assert_eq!(states_of(&rig.coverage("portraits")), "failed 1");
        rig.fakes.is_a(json!("Group"), None, None);
        rig.pass_time(HOUR + Duration::from_secs(60)).await;
        rig.settled().await;
        assert!(is_near(rig.middle().await, RED));
        rig.stop().await;
    }

    /// Then only a picture with a face is a portrait, and no link is known.
    #[tokio::test]
    async fn artist_is_looked_for_with_musicbrainz_off() {
        let off = Lookups {
            musicbrainz: false,
            ..ON
        };
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), Some("Q42"), None);
        fakes.has_fanart(&[square(300, RED), face()], &[]);
        let mut rig = Rig::over(fakes, off, "", |music| {
            write_by(music, "Low Tide", "Wren Calloway", Some(ARTIST));
        });
        rig.start();
        until("shown", || rig.artist().artist.portrait).await;
        assert!(!is_near(rig.middle().await, RED));
        let asked = rig.fakes.asked_about_artists();
        assert_eq!((asked[0], asked[3]), (0, 0));
        rig.stop().await;
    }

    /// It is asked nothing more, and the others go on.
    #[tokio::test]
    async fn service_that_refuses_its_key_is_passed_over() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), Some("Q42"), None);
        // How TheAudioDB answers a wrong key.
        fakes
            .theaudiodb
            .reply("artist".to_owned(), 404, &JSON, "{}");
        fakes.has_commons((1300, 900), &square(300, GREEN));
        let mut rig = started(fakes).await;
        assert!(is_near(rig.middle().await, GREEN));
        let audiodb = rig.provider("theaudiodb");
        assert_eq!(audiodb["credential"]["state"], "refused");
        rig.looked_at("artist_header").await;
        assert_eq!(rig.fakes.theaudiodb.seen().len(), 1);
        rig.stop().await;
    }

    /// The request goes with the key that it was made with, and is made again with the
    /// other. It is no failure of the artist's.
    #[tokio::test]
    async fn replaced_key_goes_on_with_what_was_under_way() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(300, RED)], &[]);
        let list = format!("music/{ARTIST}");
        let held = fakes.fanarttv.hold(&list);
        let mut rig = by_artist(fakes, Some(ARTIST));
        rig.start();
        until("asked", || !rig.fakes.fanarttv.seen().is_empty()).await;
        rig.sets(json!({"key": "fanarttv", "credential": "SECOND"}));
        rig.settled().await;
        assert_eq!(rig.middle().await, Some(RED));
        let seen = rig.fakes.fanarttv.seen().into_iter();
        let keys: Vec<_> = seen
            .filter(|seen| seen.path.contains(&list))
            .map(|seen| seen.header("api-key").unwrap().to_owned())
            .collect();
        assert_eq!(keys, ["SENTINEL", "SECOND"]);
        assert_eq!(rig.failures(), 0);
        drop(held);
        rig.stop().await;
    }

    /// Nothing more is sent to it, and nobody goes on trying.
    #[tokio::test]
    async fn service_switched_off_meanwhile_is_let_go() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(300, RED)], &[]);
        let list = format!("music/{ARTIST}");
        let held = fakes.fanarttv.hold(&list);
        let mut rig = by_artist(fakes, Some(ARTIST));
        rig.start();
        until("asked", || !rig.fakes.fanarttv.seen().is_empty()).await;
        rig.sets(json!({"key": "fanarttv", "on": false}));
        drop(held);
        rig.settled().await;
        assert_eq!(rig.fakes.fanarttv.seen().len(), 1);
        assert_eq!(rig.middle().await, None);
        rig.stop().await;
    }

    /// Each kind of picture goes by those that have it, whatever others are asked for.
    #[tokio::test]
    async fn kind_that_nobody_is_asked_for_says_why() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), None, None);
        let mut rig = started(fakes).await;
        let states = |rig: &Rig| {
            let states = ["covers", "portraits", "headers"];
            states.map(|measure| states_of(&rig.coverage(measure)))
        };
        assert_eq!(states(&rig), ["absent 1", "absent 1", "absent 1"]);
        for key in ["fanarttv", "theaudiodb", "wikimedia"] {
            rig.sets(json!({"key": key, "on": false}));
        }
        // Discogs has portraits and no headers.
        rig.settled().await;
        assert_eq!(states(&rig), ["absent 1", "absent 1", "off 1"]);
        lock(&rig.core.reconciler().availability)
            .denied
            .insert("discogs");
        assert_eq!(states(&rig), ["absent 1", "credential_refused 1", "off 1"]);
        // With its key gone Fanart.tv has none, whoever else is off.
        rig.sets(json!({"key": "fanarttv", "on": true, "credential": null}));
        assert_eq!(
            states(&rig),
            ["absent 1", "credential_refused 1", "no_credential 1"]
        );
        for key in ["coverartarchive", "itunes", "discogs"] {
            rig.sets(json!({"key": key, "on": false}));
        }
        assert_eq!(
            states(&rig),
            ["off 1", "no_credential 1", "no_credential 1"]
        );
        rig.stop().await;
    }

    /// Their links would be asked for first, which are of no use then.
    #[tokio::test]
    async fn unlinked_artist_waits_for_nobody_that_cannot_be_asked() {
        let rig = by_artist(Fakes::start(), Some(ARTIST));
        let told = |measure| {
            let of = rig.coverage(measure);
            (states_of(&of), of["outstanding"].clone())
        };
        assert_eq!(told("portraits"), ("waiting 1".into(), json!(1)));
        assert_eq!(told("headers"), ("waiting 1".into(), json!(1)));
        for key in ["theaudiodb", "wikimedia", "discogs"] {
            rig.sets(json!({"key": key, "on": false}));
        }
        rig.sets(json!({"key": "fanarttv", "credential": null}));
        assert_eq!(told("portraits"), ("no_credential 1".into(), json!(0)));
        assert_eq!(told("headers"), ("no_credential 1".into(), json!(0)));
        rig.sets(json!({"key": "fanarttv", "on": false}));
        assert_eq!(told("portraits"), ("off 1".into(), json!(0)));
        assert_eq!(told("headers"), ("off 1".into(), json!(0)));
    }

    #[tokio::test]
    async fn coverage_has_each_kind_of_picture() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(300, RED)], &[]);
        let mut rig = started(fakes).await;
        let states = ["covers", "portraits", "headers"];
        let states = states.map(|measure| states_of(&rig.coverage(measure)));
        assert_eq!(states, ["absent 1", "fetched 1", "absent 1"]);
        // Without a key of the program's Fanart.tv is not asked.
        rig.stop().await;
        let run = Run {
            lookups: ON,
            artist_keys: ArtistKeys::find(|_| None, Path::new("")),
            ..Default::default()
        };
        let lookups = Providers::of(
            &run,
            run.lookups.enabled,
            None,
            &run.artwork.policies().unwrap(),
        );
        assert!(lookups.lacks_token("fanarttv"));
        assert!(!lookups.lacks_token("theaudiodb") && !lookups.lacks_token("wikimedia"));
    }
}

mod choices {
    use super::*;

    /// The folder has one, Fanart.tv two, and Wikimedia Commons a header.
    async fn choosing() -> Rig {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(
            &[square(300, RED), square(320, GREEN)],
            &[
                png_of(RgbImage::from_pixel(1200, 400, Rgb(RED))),
                png_of(RgbImage::from_pixel(1200, 400, Rgb(GREEN))),
            ],
        );
        let rig = by_artist(fakes, Some(ARTIST));
        rig.imports(&square(200, BLUE));
        let mut rig = rig;
        rig.start();
        rig.settled().await;
        rig
    }

    #[tokio::test]
    async fn folder_portrait_goes_before_a_fetched_one() {
        let mut rig = choosing().await;
        assert!(is_near(rig.middle().await, BLUE));
        assert_eq!(rig.artist().portrait_source, None);
        assert_eq!(states_of(&rig.coverage("portraits")), "local 1");
        assert_eq!(rig.sizes("artist_portrait"), [""; 0]);
        rig.stop().await;
    }

    #[tokio::test]
    async fn each_act_on_a_portrait_is_undone() {
        let mut rig = choosing().await;
        let kind = "artist_portrait";
        let offers = rig.looked_at(kind).await;
        let tiles = offers["tiles"].as_array().unwrap();
        assert_eq!(tiles.len(), 3);
        assert_eq!(
            (&tiles[0]["kind"], &tiles[0]["isAutomatic"]),
            (&json!("own"), &json!(true))
        );
        assert_eq!(offers["inForce"], "own");
        let picked = rig.chooses_for(kind, json!({"type": "tile", "tileId": tiles[2]["tileId"]}));
        assert!(is_near(rig.middle().await, GREEN));
        assert_eq!(rig.artist().portrait_source.unwrap().source, "fanarttv");
        assert_eq!(rig.artist_offers(kind)["inForce"], "picked");
        let none = rig.chooses_for(kind, json!({"type": "none"}));
        let page = rig.artist();
        assert_eq!((page.artist.image_id, page.portrait_source), (None, None));
        rig.undoes_choice(&none);
        assert!(is_near(rig.middle().await, GREEN));
        let automatic = rig.chooses_for(kind, json!({"type": "automatic"}));
        assert!(is_near(rig.middle().await, BLUE));
        rig.undoes_choice(&automatic);
        assert!(is_near(rig.middle().await, GREEN));
        // What the first pick had replaced was nothing, and it was made again since.
        let undo = json!({"commandId": CommandId::from(rig.core.new_id().unwrap()),
            "decisionId": picked});
        assert!(rig.answer("artwork.undo", undo).is_err());
        rig.stop().await;
    }

    #[tokio::test]
    async fn each_act_on_a_header_is_undone() {
        let mut rig = choosing().await;
        let kind = "artist_header";
        let colour = async || {
            rig.header(64)
                .await
                .map(|header| header.get_pixel(32, 10).0)
        };
        assert!(is_near(colour().await, RED));
        let offers = rig.looked_at(kind).await;
        assert_eq!(offers["inForce"], "automatic");
        let second = offers["tiles"][1]["tileId"].clone();
        rig.chooses_for(kind, json!({"type": "tile", "tileId": second}));
        assert!(is_near(colour().await, GREEN));
        let none = rig.chooses_for(kind, json!({"type": "none"}));
        assert_eq!(rig.artist().header_image_id, None);
        rig.undoes_choice(&none);
        assert!(is_near(colour().await, GREEN));
        rig.chooses_for(kind, json!({"type": "automatic"}));
        assert!(is_near(colour().await, RED));
        // The portrait was never touched.
        assert!(is_near(rig.middle().await, BLUE));
        rig.stop().await;
    }

    /// Its record is enough to have it again. It goes by the artist's ID.
    #[tokio::test]
    async fn pick_outlasts_its_offer_and_the_cache() {
        let mut rig = choosing().await;
        let kind = "artist_portrait";
        let offers = rig.looked_at(kind).await;
        let tile = offers["tiles"][2]["tileId"].clone();
        rig.chooses_for(kind, json!({"type": "tile", "tileId": tile}));
        let record = rig.rows("SELECT record FROM curation_decision WHERE kind = 'picture_choice'");
        let record: Value = serde_json::from_str(&record[0]).unwrap();
        assert_eq!(record["role"], kind);
        let artist = json!({"scheme": "musicbrainz:artist", "value": ARTIST});
        assert_eq!(record["artist"], artist);
        rig.fakes.has_fanart(&[square(300, RED)], &[]);
        rig.lose_pictures_and_offers().await;
        // Nothing takes its place meanwhile, not even the folder's.
        assert_eq!(rig.artist().artist.image_id, None);
        rig.fakes
            .fanarttv
            .reply("thumb/1.png".to_owned(), 200, &[], square(320, GREEN));
        rig.start();
        until("shown again", || rig.artist().artist.portrait).await;
        assert!(is_near(rig.middle().await, GREEN));
        rig.stop().await;
    }

    /// Not even the folder's portrait takes its place, until the listener undoes it.
    #[tokio::test]
    async fn pick_that_nobody_can_download_stands() {
        for (source, address) in [
            ("fanarttv", None),
            ("retired", Some("https://retired.example/1")),
        ] {
            let mut rig = choosing().await;
            let kind = "artist_portrait";
            rig.looked_at(kind).await;
            let subject = json!({"type": kind, "artistId": rig.artist().artist.artist_id});
            let decision = rig.picks_as(&subject, "artistthumb/1", |pick| {
                pick.source = source.to_owned();
                pick.address = address.map(str::to_owned);
            });
            rig.lose_pictures().await;
            // Nobody offers it any more.
            rig.fakes.has_fanart(&[square(300, RED)], &[]);
            let library = rig.scratch.path().join("data/library.db");
            let db = rusqlite::Connection::open(library).unwrap();
            db.execute("DELETE FROM artwork_lookup", []).unwrap();
            drop(db);
            rig.reopen(ON, "").await;
            rig.start();
            rig.settled().await;
            let offers = rig.looked_at(kind).await;
            assert_eq!(
                (&offers["inForce"], &offers["pickState"]),
                (&json!("picked"), &json!("not_there"))
            );
            assert_eq!(offers["decisionId"], decision);
            let tiles = offers["tiles"].as_array().unwrap().iter();
            let chosen: Vec<_> = tiles.filter(|tile| tile["isChosen"] == true).collect();
            assert_eq!(chosen.len(), 1);
            assert_eq!(chosen[0]["sources"][0]["key"], source);
            assert_eq!(rig.artist().artist.image_id, None);
            rig.undoes_choice(&decision);
            assert!(is_near(rig.middle().await, BLUE));
            rig.stop().await;
        }
    }

    /// It is none without the pick, neither at once nor when the service is asked anew.
    #[tokio::test]
    async fn picked_portrait_without_a_face_shows_by_the_pick_alone() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), None, None);
        fakes.has_fanart(&[square(400, RED)], &[]);
        let file = "thumb/0.png".to_owned();
        fakes.fanarttv.reply(file.clone(), 503, &[], "");
        let mut rig = started(fakes).await;
        let kind = "artist_portrait";
        let decision = rig.picks_pending(kind, "fanarttv");
        rig.fakes.fanarttv.reply(file, 200, &[], square(400, RED));
        until("shown", || rig.artist().artist.portrait).await;
        let offers = "SELECT status FROM artwork_offer WHERE key_kind = 'artist'";
        assert_eq!(rig.rows(offers), ["dropped"]);
        rig.stop().await;
        let library = rig.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let sql = "DELETE FROM artwork_lookup WHERE key_kind = 'artist'";
        db.execute(sql, []).unwrap();
        drop(db);
        rig.reopen(ON, "").await;
        rig.start();
        rig.looked_at(kind).await;
        assert_eq!(rig.rows(offers), ["dropped"]);
        assert!(is_near(rig.middle().await, RED));
        rig.undoes_choice(&decision);
        assert!(!rig.artist().artist.portrait);
        rig.settled().await;
        assert!(!rig.artist().artist.portrait);
        rig.stop().await;
    }

    /// The larger of the two shows once the pick is undone, though it was downloaded for
    /// the pick.
    #[tokio::test]
    async fn picked_portrait_keeps_its_place_by_size() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Group"), None, None);
        fakes.has_fanart(&[square(400, RED)], &[]);
        fakes.has_audiodb(&square(700, GREEN));
        let file = "images/thumb.png".to_owned();
        fakes.theaudiodb.reply(file, 503, &[], "");
        let mut rig = started(fakes).await;
        let decision = rig.picks_pending("artist_portrait", "theaudiodb");
        rig.fakes.has_audiodb(&square(700, GREEN));
        until("picked", || {
            let source = rig.artist().portrait_source;
            source.is_some_and(|source| source.source == "theaudiodb")
        })
        .await;
        let size = "SELECT width || ' x ' || height FROM artwork_offer
                    WHERE source = 'theaudiodb' AND key_kind = 'artist'";
        assert_eq!(rig.rows(size), ["700 x 700"]);
        rig.undoes_choice(&decision);
        rig.settled().await;
        assert!(is_near(rig.middle().await, GREEN));
        rig.stop().await;
    }

    /// Neither the task nor a listener who looks has it downloaded.
    #[tokio::test]
    async fn pick_waits_in_a_build_that_cuts_no_artists() {
        let fakes = Fakes::start();
        fakes.is_a(json!("Person"), None, Some(72));
        let uri = format!("{}wren.png", fakes.discogs.base_url());
        let artist = json!({"id": 72, "images": [
            {"type": "primary", "uri": uri, "width": 300, "height": 300}]});
        fakes.discogs.artist(72, 200, &artist.to_string());
        fakes.discogs.file("wren.png", 503, &[]);
        let mut rig = started(fakes).await;
        let kind = "artist_portrait";
        rig.stop().await;
        rig.picks_pending(kind, "discogs");
        rig.fakes.discogs.file("wren.png", 200, &square(300, BLUE));
        let asked = rig.fakes.discogs.seen().len();
        let mut services = rig.fakes.services(ON, "");
        services.providers.artwork.as_mut().unwrap().cuts_artists = false;
        (rig.core, rig.session) = reopened(&rig.core, &rig.scratch, services);
        assert!(rig.plan().ready.is_empty());
        let offers = rig.artist_offers(kind);
        assert_eq!(offers["pickState"], "off");
        let command = CommandId::from(rig.core.new_id().unwrap());
        let look = json!({"commandId": command, "target": offers["target"]});
        assert_eq!(rig.call("artwork.look", look)["looking"], false);
        rig.start();
        rig.settled().await;
        assert_eq!(rig.fakes.discogs.seen().len(), asked);
        // Another build downloads it.
        rig.reopen(ON, "").await;
        rig.start();
        until("shown", || rig.artist().artist.portrait).await;
        assert!(is_near(rig.middle().await, BLUE));
        rig.stop().await;
    }

    /// One without an ID can still have the folder's portrait hidden.
    #[tokio::test]
    async fn artist_without_an_id_can_have_no_picture() {
        let rig = by_artist(Fakes::start(), None);
        rig.chooses_for("artist_portrait", json!({"type": "none"}));
        assert_eq!(rig.artist_offers("artist_portrait")["inForce"], "none");
        let record = rig.rows("SELECT record FROM curation_decision").remove(0);
        assert!(record.contains("ritornel:artist"), "{record}");
    }

    /// Albums are not identified again for it, and clients are told.
    #[tokio::test]
    async fn choice_is_no_evidence() {
        let mut rig = choosing().await;
        let mark = || {
            let mark = |library: &LibraryStore| library.identification_mark().unwrap();
            rig.core.with_library(|_, library| mark(library)).unwrap()
        };
        let before = mark();
        rig.told();
        let none = rig.chooses_for("artist_header", json!({"type": "none"}));
        rig.undoes_choice(&none);
        assert_eq!(mark(), before);
        assert!(rig.told().iter().all(|of| *of == LibraryChange::Artwork));
        rig.stop().await;
    }
}

#[tokio::test]
async fn release_credits_wake_both_artist_lookups() {
    let fakes = Fakes::start();
    let mut release = described(1, &[]);
    let artist = &mut release["artist-credit"][0]["artist"];
    artist["id"] = json!("125ec42a-7229-4250-afc5-e057484327fe");
    fakes.musicbrainz.release(&release_id(1), &release);
    fakes.is_a(json!("Group"), None, None);
    fakes.has_fanart(
        &[square(300, RED)],
        &[png_of(RgbImage::from_pixel(1200, 400, Rgb(GREEN)))],
    );
    let mut rig = Rig::started(1, fakes);
    rig.settled().await;
    assert_eq!(
        rig.rows("SELECT outcome FROM release_identification"),
        ["attached"]
    );
    assert_eq!(rig.fakes.asked_about_artists(), [0; 5]);
    let wakes = rig.core.reconciler().woken();
    release["artist-credit"][0]["artist"]["id"] = json!(ARTIST);
    crate::crediting::tests::store_release(&rig.core, release).await;
    assert!(wakes.has_changed().unwrap());
    rig.core
        .reconciler()
        .wake(crate::reconciler::Stage::Credits);
    rig.settled().await;
    assert!(is_near(rig.middle().await, RED));
    assert_eq!(rig.sizes("artist_header"), ["1200 x 400"]);
    for measure in ["portraits", "headers"] {
        assert_eq!(states_of(&rig.coverage(measure)), "fetched 1");
    }
    let kind = "artist_portrait";
    let offers = rig.looked_at(kind).await;
    let tile = &offers["tiles"][0]["tileId"];
    let decision = rig.chooses_for(kind, json!({"type":"tile","tileId":tile}));
    assert_eq!(rig.artist_offers(kind)["inForce"], "picked");
    rig.undoes_choice(&decision);
    assert_eq!(rig.artist_offers(kind)["inForce"], "automatic");
    assert!(is_near(rig.middle().await, RED));
    rig.stop().await;
}

#[tokio::test]
async fn look_retries_a_missing_pick_from_the_second_alias() {
    let fakes = Fakes::start();
    let aliases = [(1, "Fern Depot"), (2, "Depot, Fern")];
    for (n, name) in aliases {
        let mut release = described(n, &[]);
        release["artist-credit"][0] = json!({"name": name, "artist": {"id": ARTIST, "name": name}});
        fakes.musicbrainz.release(&release_id(n), &release);
    }
    fakes.is_a(json!("Group"), None, None);
    fakes.has_fanart(&[square(300, RED)], &[]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        for (n, name) in aliases {
            let album = format!("Album {n}");
            crate::identifying::tests::write_tagged_by(music, &album, &release_id(n), name);
        }
    });
    rig.start();
    rig.settled().await;
    let kind = "artist_portrait";
    let tile = rig.artist_offers(kind)["tiles"][0]["tileId"].clone();
    rig.chooses_for(kind, json!({"type": "tile", "tileId": tile}));
    let aliases = rig
        .rows("SELECT subject_key FROM artwork_display WHERE override_own = 1 ORDER BY entity_id");
    assert_eq!(aliases.len(), 2);
    rig.fakes.has_fanart(&[], &[]);
    rig.lose_pictures_and_offers().await;
    assert!(rig.sizes(kind).is_empty());
    let plan = rig.plan();
    let picks = plan.ready.values().flatten().filter(
        |task| matches!(task, Task::Picture(search) if matches!(**search, Search::Pick(_))),
    );
    assert_eq!(picks.count(), 1);

    // Only the interactive look can recover the picture, now absent from the offers.
    let worker = tokio::spawn(looks(Arc::clone(&rig.core)));
    let second = ritornel_contract::ArtistId::from(aliases[1].parse::<Id>().unwrap());
    let subject = json!({"type": kind, "artistId": second});
    let offers = rig.call("artwork.offers", json!({"subject": subject}));
    let command = CommandId::from(rig.core.new_id().unwrap());
    let look = json!({"commandId": command, "target": offers["target"]});
    assert_eq!(rig.call("artwork.look", look)["looking"], true);
    until("look finished", || {
        *rig.core.artwork().looks.count().borrow() == 0
    })
    .await;
    assert_eq!(rig.sizes(kind).len(), 2);
    rig.core.begin_shutdown();
    worker.await.unwrap();
}
