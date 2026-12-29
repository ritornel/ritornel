//! Picture credits on album and artist pages.

use gpui::{
    InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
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

/// Only the link handles activation, including when it sits in a selectable tile.
pub(crate) fn link(
    id: impl Into<SharedString>,
    text: impl Into<SharedString>,
    url: Option<String>,
) -> gpui::Div {
    let id = id.into();
    let text = text.into();
    let line = div().max_w_full();
    let Some(url) = url.filter(|url| web_url(url)) else {
        return line.child(text);
    };
    let button = div()
        .id(id.clone())
        .debug_selector(move || id.to_string())
        .max_w_full()
        .rounded(px(theme::radius::SM))
        .cursor_pointer()
        .keyboard_button(text.clone(), theme::focus_ring())
        .hover(|s| s.underline().text_color(theme::ink()))
        .active(theme::pressed)
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.open_url(&url);
        })
        .child(text);
    line.child(ritornel_ui::reveal_focus(button))
}

#[derive(IntoElement)]
struct Credit {
    commons: bool,
    id: SharedString,
    text: String,
    url: Option<String>,
}

impl Credit {
    fn new(
        id: impl Into<SharedString>,
        source: &str,
        text: &Option<String>,
        url: &Option<String>,
    ) -> Option<Self> {
        Some(Self {
            commons: source == "wikimedia",
            id: id.into(),
            text: text
                .as_ref()
                .filter(|text| !text.trim().is_empty())?
                .clone(),
            url: url.clone().filter(|s| web_url(s)),
        })
    }

    fn inline(self) -> gpui::Div {
        if self.url.is_some() {
            return link(self.id, self.text, self.url);
        }
        div()
            .debug_selector(move || self.id.to_string())
            .child(self.text)
    }
}

/// Split the hub's credit for disclosure. A single field can be either
/// the author or a license.
fn commons(text: &str) -> (&str, &str) {
    let text = text.strip_suffix(" (Wikimedia Commons)").unwrap_or(text);
    if let Some(pair) = text.rsplit_once(" — ") {
        return pair;
    }
    match text.split_whitespace().next() {
        _ if text == "Wikimedia Commons" => ("", ""),
        Some("CC" | "CC0" | "GFDL" | "GPL" | "FAL" | "Attribution") => ("", text),
        _ if text.starts_with("Public domain") => ("", text),
        _ => (text, ""),
    }
}

impl RenderOnce for Credit {
    fn render(self, window: &mut gpui::Window, cx: &mut gpui::App) -> impl IntoElement {
        let line = div().max_w_full().text_size(px(theme::text::LABEL));
        if !self.commons {
            return line.child(self.inline());
        }
        let Self { id, text, url, .. } = self;
        let (kind, text) = ["Portrait: ", "Header: "]
            .into_iter()
            .find_map(|kind| text.strip_prefix(kind).map(|text| (kind, text)))
            .unwrap_or(("", &text));
        let (author, license) = commons(text);
        if author.is_empty() && license.is_empty() && url.is_none() {
            return line.child(format!("{kind}Wikimedia Commons"));
        }
        let state = window.use_keyed_state(
            SharedString::from(format!("details-{id}-{url:?}")),
            cx,
            |_, _| false,
        );
        let open = *state.read(cx);
        let title = if author.is_empty() {
            "Wikimedia Commons"
        } else {
            author
        };
        let selector = id.clone();
        let toggle = div()
            .id(id.clone())
            .debug_selector(move || selector.to_string())
            .cursor_pointer()
            .rounded(px(theme::radius::SM))
            .keyboard_disclosure(
                format!("{kind}{title} · Wikimedia Commons"),
                open,
                theme::focus_ring(),
            )
            .hover(theme::hovered_ink)
            .active(theme::pressed)
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                state.update(cx, |open, cx| {
                    *open = !*open;
                    cx.notify();
                });
            })
            .flex()
            .items_center()
            .gap(px(theme::space::SM))
            .child(format!("{kind}{title}"))
            .child(crate::icons::disclosure(open));
        line.child(ritornel_ui::reveal_focus(toggle))
            .when(open, |line| {
                let details = SharedString::from(format!("{id}-details"));
                line.child(
                    div()
                        .id(details.clone())
                        .debug_selector(move || details.to_string())
                        .mt(px(theme::space::SM))
                        .cursor_default()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .when(!author.is_empty(), |d| {
                            d.child(div().child(format!("Author  {author}")))
                        })
                        .when(!license.is_empty(), |d| {
                            d.child(div().child(format!("License  {license}")))
                        })
                        .when_some(url, |d, url| {
                            d.child(link(
                                format!("{id}-file"),
                                "File on Wikimedia Commons",
                                Some(url),
                            ))
                        }),
                )
            })
    }
}

pub(super) fn tile(
    id: String,
    source: &ritornel_contract::ArtworkTileSource,
) -> Option<impl IntoElement + use<>> {
    let credit = Credit::new(id, &source.key, &source.credit, &source.credit_url)?;
    Some(div().text_color(theme::dim()).child(credit))
}

/// How much a cover's credit takes under it, with the gap between the two.
pub(crate) const HEIGHT: f32 = 22.;

pub(crate) fn cover(source: &CoverSource) -> Option<gpui::Div> {
    let credit = Credit::new(
        "cover-credit",
        &source.source,
        &source.credit,
        &source.credit_url,
    )?;
    Some(caption().child(credit.inline()))
}

pub(crate) fn caption() -> gpui::Div {
    div()
        .text_color(theme::dim())
        .text_size(px(theme::text::LABEL))
        .line_height(px(HEIGHT - 4.))
        .mt(px(4.))
        .h(px(HEIGHT - 4.))
        .max_w_full()
        .truncate()
}

pub(crate) fn artist(
    portrait: Option<&ArtworkSource>,
    header: Option<&ArtworkSource>,
) -> Option<gpui::Div> {
    let credits = artist_credits(portrait, header);
    if credits.is_empty() {
        return None;
    }
    let footer = div()
        .text_size(px(theme::text::LABEL))
        .text_color(theme::faint())
        .debug_selector(|| "artist-credits".into())
        .mt(px(28.))
        .pt(px(14.))
        .border_t_1()
        .border_color(theme::line());
    Some(lines(footer, credits))
}

pub(crate) fn portraits<'a>(
    sources: impl IntoIterator<Item = &'a ArtworkSource>,
    line: gpui::Div,
) -> Option<gpui::Div> {
    let mut discogs = false;
    let mut seen = std::collections::HashSet::new();
    let mut credits = Vec::new();
    for source in sources {
        let Some(mut credit) = Credit::new(
            format!("person-credit-{}", credits.len()),
            &source.source,
            &source.credit,
            &source.credit_url,
        ) else {
            continue;
        };
        if source.source == "discogs" {
            if discogs {
                continue;
            }
            discogs = true;
            credit.text = crate::words::credits::FROM_DISCOGS.into();
        }
        if seen.insert((credit.text.clone(), credit.url.clone())) {
            credits.push(credit);
        }
    }
    if credits.is_empty() {
        return None;
    }
    let line = line.child(crate::words::credits::PORTRAITS);
    Some(lines(line, credits))
}

fn lines(footer: gpui::Div, credits: Vec<Credit>) -> gpui::Div {
    footer
        .flex()
        .flex_wrap()
        .items_start()
        .gap(px(theme::space::MD))
        .children(credits)
}

fn artist_credits(portrait: Option<&ArtworkSource>, header: Option<&ArtworkSource>) -> Vec<Credit> {
    let credit = |id, source: &ArtworkSource| {
        Credit::new(id, &source.source, &source.credit, &source.credit_url)
    };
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
    fn commons_preserves_the_named_author() {
        for name in [
            "Wren (talk show host)",
            "Talk Talk",
            "wren@home",
            "Wren — Bram",
        ] {
            let line = format!("{name} — CC BY 4.0 (Wikimedia Commons)");
            assert_eq!(commons(&line), (name, "CC BY 4.0"));
        }
        assert_eq!(commons("Wren (Wikimedia Commons)"), ("Wren", ""));
    }

    #[test]
    fn commons_recognizes_a_license_without_an_author() {
        for license in [
            "CC BY 4.0",
            "Public domain",
            "GPL",
            "FAL",
            "Attribution",
            "GFDL",
            "CC0",
        ] {
            let line = format!("{license} (Wikimedia Commons)");
            assert_eq!(commons(&line), ("", license));
        }
        assert_eq!(commons("Wikimedia Commons"), ("", ""));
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
