//! Picture credits on album and artist pages.

use gpui::{
    InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder, px,
};
use ritornel_contract::{ArtworkSource, CoverSource};
use ritornel_ui::InteractiveExt as _;

use crate::theme;

pub(crate) const HEIGHT: f32 = 22.;

fn web_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url
            .parse::<hyper::Uri>()
            .is_ok_and(|uri| uri.host().is_some_and(|h| !h.is_empty()))
}

pub(crate) struct Credit {
    id: &'static str,
    text: String,
    url: Option<String>,
}

impl Credit {
    fn new(id: &'static str, text: &Option<String>, url: &Option<String>) -> Option<Self> {
        Some(Self {
            id,
            text: text
                .as_ref()
                .filter(|text| !text.trim().is_empty())?
                .clone(),
            url: url.clone().filter(|s| web_url(s)),
        })
    }

    pub(crate) fn line(self) -> impl IntoElement {
        let Self { id, text, url } = self;
        div()
            .id(id)
            .self_start()
            .max_w_full()
            .debug_selector(move || id.into())
            .mt(px(4.))
            .h(px(HEIGHT - 4.))
            .truncate()
            .text_size(px(theme::text::LABEL))
            .text_color(theme::faint())
            .when_some(url, |line, url| {
                line.cursor_pointer()
                    .keyboard_button(text.clone(), theme::focus_ring())
                    .hover(|s| s.underline().text_color(theme::ink()))
                    .on_click(move |_, _, cx| cx.open_url(&url))
            })
            .child(text)
    }
}

pub(crate) fn cover(source: &CoverSource) -> Option<impl IntoElement + use<>> {
    Some(Credit::new("cover-credit", &source.credit, &source.credit_url)?.line())
}

pub(crate) fn artist(
    portrait: Option<&ArtworkSource>,
    header: Option<&ArtworkSource>,
) -> Vec<Credit> {
    let credit = |id, source: &ArtworkSource| Credit::new(id, &source.credit, &source.credit_url);
    let portrait = portrait.and_then(|s| credit("portrait-credit", s));
    let header = header.and_then(|s| credit("header-credit", s));
    match (portrait, header) {
        (Some(mut p), Some(mut h)) if p.text != h.text || p.url != h.url => {
            p.text.insert_str(0, "Portrait: ");
            h.text.insert_str(0, "Header: ");
            vec![p, h]
        }
        (p, h) => p.or(h).into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_distinct_credits_need_labels() {
        let source = |name: &str, url: &str| ArtworkSource {
            source: "commons".into(),
            credit: Some(name.into()),
            credit_url: Some(url.into()),
        };
        let first = source("A. Ink · CC BY", "https://example.org/1");
        let other = source("Fanart.tv", "https://example.org/2");
        let same_name = source("A. Ink · CC BY", "https://example.org/2");
        let lines = |p, h| artist(p, h).into_iter().map(|c| c.text).collect::<Vec<_>>();
        assert!(lines(None, None).is_empty());
        let bad = source("Ink", "file:///portrait");
        let empty = source("Ink", "");
        assert_eq!(lines(Some(&bad), Some(&empty)), ["Ink"]);
        let blank = source(" ", "");
        assert!(lines(Some(&blank), None).is_empty());
        assert_eq!(lines(Some(&first), None), ["A. Ink · CC BY"]);
        assert_eq!(lines(None, Some(&other)), ["Fanart.tv"]);
        assert_eq!(lines(Some(&first), Some(&first)), ["A. Ink · CC BY"]);
        assert_eq!(
            lines(Some(&first), Some(&other)),
            ["Portrait: A. Ink · CC BY", "Header: Fanart.tv"]
        );
        assert_eq!(lines(Some(&first), Some(&same_name)).len(), 2);
    }

    #[test]
    fn credit_links_require_a_web_address() {
        for link in ["https://example.org/release/1", "http://example.org/"] {
            assert!(web_url(link));
        }
        for link in [
            "file:///album",
            "javascript:void(0)",
            "https://",
            "http:///path",
            "",
        ] {
            assert!(!web_url(link));
        }
    }
}
