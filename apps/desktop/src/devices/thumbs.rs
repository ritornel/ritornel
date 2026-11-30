//! The small covers of a device's rows, and the portraits of its artists,
//! read as they are first drawn and kept while the page is, up to a bound.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    Context, Div, InteractiveElement, ParentElement, Pixels, RenderImage, Styled, StyledImage, div,
    img, px,
};
use ritornel_contract::{Id, SyncDeviceGroupBy};

use super::DevicesPage;
use crate::net::{Net, NoArt};
use crate::theme;

/// How big a row's cover is, in points.
pub(crate) const SIDE: f32 = 30.;
/// The pixels it is read at, for the sharpest screens.
const PX: u32 = 60;
/// The most kept at once.
const MOST: usize = 400;

#[derive(Default)]
pub(crate) struct Thumbs {
    pictures: HashMap<Id, Arc<RenderImage>>,
    in_flight: HashSet<Id>,
    missing: HashSet<Id>,
    retries: crate::covers::Retries,
    fetches: crate::covers::FetchBag,
    /// What the frame being drawn shows.
    drawn: HashSet<Id>,
}

impl Thumbs {
    /// A frame begins.
    pub(crate) fn frame(&mut self) {
        self.drawn.clear();
    }

    /// A cover, or its ground until it is read.
    pub(crate) fn cover(&mut self, art: Option<Id>) -> Div {
        self.thumb(art, "thumb", px(4.))
    }

    /// An artist's portrait, round as on the Artists page, or its ground
    /// until it is read.
    pub(crate) fn portrait(&mut self, art: Option<Id>) -> Div {
        self.thumb(art, "portrait", px(SIDE / 2.))
    }

    /// What leads a group of rows: an artist's portrait where the rows are
    /// grouped by artist, and otherwise a cover.
    pub(crate) fn of_group(&mut self, by: SyncDeviceGroupBy, art: Option<Id>) -> Div {
        match by {
            SyncDeviceGroupBy::Artist => self.portrait(art),
            _ => self.cover(art),
        }
    }

    fn thumb(&mut self, art: Option<Id>, name: &'static str, radius: Pixels) -> Div {
        let picture = art.and_then(|art| {
            self.drawn.insert(art);
            self.pictures.get(&art).cloned()
        });
        div()
            .debug_selector(move || name.into())
            .relative()
            .flex_none()
            .size(px(SIDE))
            .rounded(radius)
            .bg(theme::fill())
            .children(picture.map(|picture| {
                img(picture)
                    .absolute()
                    .top_0()
                    .left_0()
                    .size(px(SIDE))
                    .rounded(radius)
                    .object_fit(gpui::ObjectFit::Cover)
            }))
    }

    /// Lets every picture go.
    pub(crate) fn drain(&mut self) -> Vec<Arc<RenderImage>> {
        self.fetches.clear();
        self.in_flight.clear();
        self.pictures.drain().map(|(_, image)| image).collect()
    }

    /// Those that are no longer drawn, once there are too many.
    fn prune(&mut self) -> Vec<Arc<RenderImage>> {
        if self.pictures.len() <= MOST {
            return Vec::new();
        }
        let gone: Vec<Id> = self
            .pictures
            .keys()
            .copied()
            .filter(|art| !self.drawn.contains(art))
            .collect();
        gone.iter()
            .filter_map(|art| self.pictures.remove(art))
            .collect()
    }

    /// The covers of the frame just drawn that are yet to be read.
    fn wanted(&mut self) -> Vec<Id> {
        let now = Instant::now();
        let wanted: Vec<Id> = self
            .drawn
            .iter()
            .copied()
            .filter(|art| {
                !self.pictures.contains_key(art)
                    && !self.missing.contains(art)
                    && !self.in_flight.contains(art)
                    && !self.retries.waits(*art, now)
            })
            .collect();
        self.in_flight.extend(&wanted);
        wanted
    }
}

impl DevicesPage {
    /// Reads the covers the frame just drawn shows and does not have.
    pub(super) fn want_thumbs(&mut self, net: Option<&Arc<Net>>, cx: &mut Context<Self>) {
        let Some(net) = net else {
            return;
        };
        for art in self.thumbs.wanted() {
            let http = Arc::clone(&net.art);
            let sizes = net.art_sizes.clone();
            let read = net
                .rt()
                .spawn(async move { crate::covers::fetch_square(&http, &sizes, art, PX).await });
            self.thumbs.fetches.push(read.abort_handle());
            cx.spawn(async move |this, cx| {
                let answer = read.await;
                this.update(cx, |page, cx| {
                    let thumbs = &mut page.thumbs;
                    thumbs.in_flight.remove(&art);
                    match answer {
                        Ok(Ok((image, _, _))) => {
                            thumbs.retries.read(art);
                            let old = thumbs.pictures.insert(art, Arc::new(image));
                            for image in old.into_iter().chain(thumbs.prune()) {
                                crate::covers::drop_unshared(image, None, cx);
                            }
                            cx.notify();
                        }
                        Ok(Err(NoArt::Missing)) => {
                            thumbs.missing.insert(art);
                        }
                        Ok(Err(NoArt::Failed)) => {
                            let wait = thumbs.retries.failed(art, Instant::now());
                            crate::covers::notify_after(wait, cx);
                        }
                        Err(_) => {}
                    }
                })
                .ok();
            })
            .detach();
        }
    }
}
