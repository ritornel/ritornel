//! The small covers of a device's rows, and the portraits of its artists,
//! read as they are first drawn and kept while the page is, up to a bound.

use std::sync::Arc;

use gpui::{
    App, Context, Div, InteractiveElement, ParentElement, Pixels, Styled, StyledImage, div, img, px,
};
use ritornel_contract::{Id, SyncDeviceGroupBy};

use super::DevicesPage;
use crate::covers::ImageCache;
use crate::net::Net;
use crate::theme;

/// How big a row's cover is, in points.
pub(crate) const SIDE: f32 = 30.;
/// The pixels it is read at, for the sharpest screens.
const PX: u32 = 60;
/// The most kept at once.
const MOST: usize = 400;

pub(crate) struct Thumbs(ImageCache);

impl Default for Thumbs {
    fn default() -> Self {
        Self(ImageCache::prune_over(MOST))
    }
}

impl Thumbs {
    /// A frame begins.
    pub(crate) fn frame(&mut self) {
        self.0.clear_protected();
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
            self.0.protect(art);
            self.0.get(art, PX)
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
    pub(crate) fn drain(&mut self, cx: &mut App) {
        self.0.drain(None, cx);
    }

    pub(crate) fn reset_session(&mut self) {
        self.0.reset_session();
    }

    pub(crate) fn reset_retries(&mut self) {
        self.0.reset_retries();
    }
}

impl DevicesPage {
    /// Reads the covers the frame just drawn shows and does not have.
    pub(super) fn want_thumbs(&mut self, net: Option<&Arc<Net>>, cx: &mut Context<Self>) {
        if let Some(net) = net {
            self.thumbs
                .0
                .fetch_protected(net, PX, cx, |page| &mut page.thumbs.0);
        }
    }
}
