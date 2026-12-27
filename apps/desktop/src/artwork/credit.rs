//! Picture credits on album and artist pages.

use gpui::{
    InteractiveElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder, px,
};
use ritornel_contract::{ArtworkSource, CoverSource};
use ritornel_ui::InteractiveExt as _;

use crate::theme;

fn web_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url
            .parse::<hyper::Uri>()
            .is_ok_and(|uri| uri.host().is_some_and(|h| !h.is_empty()))
}

struct Credit {
    id: SharedString,
    text: String,
    url: Option<String>,
}

impl Credit {
    fn new(
        id: impl Into<SharedString>,
        text: &Option<String>,
        url: &Option<String>,
    ) -> Option<Self> {
        Some(Self {
            id: id.into(),
            text: text
                .as_ref()
                .filter(|text| !text.trim().is_empty())?
                .clone(),
            url: url.clone().filter(|s| web_url(s)),
        })
    }

    fn line(self) -> gpui::Stateful<gpui::Div> {
        let Self { id, text, url } = self;
        div()
            .id(id.clone())
            .max_w_full()
            .debug_selector(move || id.to_string())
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

/// How much a cover's credit takes under it, with the gap between the two.
pub(crate) const HEIGHT: f32 = 22.;

pub(crate) fn cover(source: &CoverSource) -> Option<gpui::Stateful<gpui::Div>> {
    let credit = Credit::new("cover-credit", &source.credit, &source.credit_url)?;
    Some(
        credit
            .line()
            .self_start()
            .mt(px(4.))
            .h(px(HEIGHT - 4.))
            .truncate(),
    )
}

pub(crate) fn artist(
    portrait: Option<&ArtworkSource>,
    header: Option<&ArtworkSource>,
) -> Option<gpui::Div> {
    let credits = artist_credits(portrait, header);
    if credits.is_empty() {
        return None;
    }
    let footer = credit_line()
        .debug_selector(|| "artist-credits".into())
        .mt(px(28.))
        .pt(px(14.))
        .border_t_1()
        .border_color(theme::line());
    Some(lines(footer, credits))
}

fn credit_line() -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .text_size(px(theme::text::LABEL))
        .text_color(theme::faint())
}

pub(crate) fn portraits(sources: &[ArtworkSource]) -> Option<gpui::Div> {
    let mut credits = sources
        .iter()
        .enumerate()
        .filter_map(|(index, source)| {
            Credit::new(
                format!("person-credit-{index}"),
                &source.credit,
                &source.credit_url,
            )
        })
        .peekable();
    credits.peek()?;
    let line = credit_line()
        .debug_selector(|| "credits-portraits".into())
        .mt(px(theme::space::MD))
        .child(format!("{}\u{a0}", crate::words::credits::PORTRAITS));
    Some(lines(line, credits))
}

fn lines(mut footer: gpui::Div, credits: impl IntoIterator<Item = Credit>) -> gpui::Div {
    for (index, credit) in credits.into_iter().enumerate() {
        if index > 0 {
            footer = footer.child(" · ");
        }
        footer = footer.child(ritornel_ui::reveal_focus(credit.line()));
    }
    footer
}

fn artist_credits(portrait: Option<&ArtworkSource>, header: Option<&ArtworkSource>) -> Vec<Credit> {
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
        let other = ArtworkSource {
            source: "discogs".into(),
            ..source("Discogs", "https://example.org/2")
        };
        let same_name = source("A. Ink · CC BY", "https://example.org/2");
        let lines = |p, h| {
            artist_credits(p, h)
                .into_iter()
                .map(|c| c.text)
                .collect::<Vec<_>>()
        };
        assert!(lines(None, None).is_empty());
        let bad = source("Ink", "file:///portrait");
        let empty = source("Ink", "");
        assert_eq!(lines(Some(&bad), Some(&empty)), ["Ink"]);
        let blank = source(" ", "");
        assert!(lines(Some(&blank), None).is_empty());
        assert_eq!(lines(Some(&first), None), ["A. Ink · CC BY"]);
        assert_eq!(lines(None, Some(&other)), ["Discogs"]);
        assert_eq!(lines(Some(&first), Some(&first)), ["A. Ink · CC BY"]);
        assert_eq!(
            lines(Some(&first), Some(&other)),
            ["Portrait: A. Ink · CC BY", "Header: Discogs"]
        );
        assert_eq!(lines(Some(&first), Some(&same_name)).len(), 2);
    }

    #[test]
    fn sources_without_per_image_credit_have_no_footer() {
        let source = |name: &str| ArtworkSource {
            source: name.into(),
            credit: None,
            credit_url: Some("https://example.org/".into()),
        };
        let portrait = source("fanarttv");
        let header = source("theaudiodb");
        assert!(artist_credits(Some(&portrait), Some(&header)).is_empty());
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
