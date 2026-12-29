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
            commons: source == "wikimedia"
                || text
                    .as_ref()
                    .is_some_and(|s| s.ends_with("(Wikimedia Commons)")),
            id: id.into(),
            text: text
                .as_ref()
                .filter(|text| !text.trim().is_empty())?
                .clone(),
            url: url.clone().filter(|s| web_url(s)),
        })
    }
}

/// Old replies may still contain wiki signatures and addresses. A file
/// credit has the form "author — license (Wikimedia Commons)".
fn commons(text: &str) -> (String, String) {
    let text = text.trim_end_matches("(Wikimedia Commons)").trim();
    if text == "Wikimedia Commons" {
        return Default::default();
    }
    let (author, license) = text.rsplit_once(" — ").unwrap_or_else(|| {
        if ["CC ", "CC0", "Public domain", "GFDL"]
            .iter()
            .any(|prefix| text.starts_with(prefix))
        {
            ("", text)
        } else {
            (text, "")
        }
    });
    let mut plain = String::new();
    let mut tag = false;
    for ch in author.chars() {
        match ch {
            '<' => tag = true,
            '>' => tag = false,
            _ if !tag => plain.push(ch),
            _ => {}
        }
    }
    let mut words = Vec::new();
    for word in plain.split_whitespace() {
        let word = word.trim_matches(['[', ']']);
        let lower = word.to_ascii_lowercase();
        if lower.contains("://")
            || lower.starts_with("//")
            || lower.contains(".com/")
            || lower.contains(".org/")
            || lower.contains('@')
        {
            words.pop_if(|w| matches!(*w, "at" | "from" | "on" | "via"));
            continue;
        }
        if matches!(
            lower.trim_matches(['(', ')', '.']),
            "talk" | "contribs" | "contributions" | "discussion" | "uploads" | "|"
        ) {
            continue;
        }
        let name = if lower.contains("user:") || lower.starts_with("commons:") {
            word.rsplit(':').next().unwrap_or_default()
        } else {
            word
        };
        if !name.is_empty() {
            words.push(name);
        }
    }
    let name = words.join(" ").replace("&amp;", "&");
    (
        name.trim_matches([' ', '·', ',', '—', '-']).to_owned(),
        license.to_owned(),
    )
}

impl RenderOnce for Credit {
    fn render(self, window: &mut gpui::Window, cx: &mut gpui::App) -> impl IntoElement {
        let Self {
            id,
            text,
            url,
            commons: wiki,
        } = self;
        let line = div().max_w_full().text_size(px(theme::text::LABEL));
        if !wiki {
            let plain = url.is_none();
            return line
                .when(plain, |line| {
                    let selector = id.clone();
                    line.debug_selector(move || selector.to_string())
                })
                .child(link(id, text, url));
        }
        let (kind, text) = ["Portrait: ", "Header: "]
            .into_iter()
            .find_map(|kind| text.strip_prefix(kind).map(|text| (kind, text)))
            .unwrap_or(("", &text));
        let (author, license) = commons(text);
        let state = window.use_keyed_state(
            SharedString::from(format!("details-{id}-{url:?}")),
            cx,
            |_, _| false,
        );
        let open = *state.read(cx);
        let title = if author.is_empty() {
            "Wikimedia Commons"
        } else {
            &author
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
            .child(format!("{kind}{title}  {}", if open { "▴" } else { "▾" }));
        line.child(ritornel_ui::reveal_focus(toggle))
            .when(open, |line| {
                line.child(
                    div()
                        .mt(px(theme::space::SM))
                        .when(!author.is_empty(), |d| {
                            d.child(div().child(format!("Author  {author}")))
                        })
                        .when(!license.is_empty(), |d| {
                            d.child(div().child(format!("License  {license}")))
                        })
                        .child(link(format!("{id}-file"), "File on Wikimedia Commons", url)),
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
    Some(caption().child(link(credit.id, credit.text, credit.url)))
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
    fn old_commons_signatures_leave_the_author_and_license() {
        let text = "<b>User:Ink</b> (talk | contribs) at https://ink.example/1";
        assert_eq!(
            commons(&format!("{text} — CC BY 4.0 (Wikimedia Commons)")),
            ("Ink".into(), "CC BY 4.0".into())
        );
        assert_eq!(
            commons("Public domain (Wikimedia Commons)"),
            ("".into(), "Public domain".into())
        );
        assert_eq!(commons("Wikimedia Commons"), Default::default());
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
