//! A draft belongs to a particular medium or held workspace. Applying the
//! draft changes only the next rip or keep command.
#![forbid(unsafe_code)]

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Div, Entity, InteractiveElement as _, ParentElement,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use ritornel_contract::{
    DiscDetail, DiscDriveState, DiscEdition, DiscLookupAction, DiscLookupSource,
    DiscManualMetadata, DiscManualTrack,
};

use super::DevicesPage;
use super::drive_menu::Panel;
use super::drives::Key;
use crate::button::{Button, Role};
use crate::input::{Field, FieldEvent};
use crate::theme;

fn draft(
    disc: &DiscDetail,
    edition: Option<&DiscEdition>,
    manual: Option<&DiscManualMetadata>,
) -> DiscManualMetadata {
    let tracks = disc
        .tracks
        .iter()
        .filter(|t| !t.is_data)
        .enumerate()
        .map(|(at, t)| {
            if let Some(song) = manual.and_then(|m| m.tracks.iter().find(|s| s.number == t.number))
            {
                return song.clone();
            }
            DiscManualTrack {
                number: t.number,
                title: edition
                    .and_then(|e| e.titles.get(at))
                    .cloned()
                    .unwrap_or_else(|| format!("Track {}", t.number)),
                artist: edition.and_then(|e| e.track_artists.get(at)).cloned(),
                composer: None,
                isrc: t.isrc.clone(),
            }
        })
        .collect();
    if let Some(m) = manual {
        return DiscManualMetadata {
            tracks,
            ..m.clone()
        };
    }
    DiscManualMetadata {
        title: edition.map(|e| e.title.clone()).unwrap_or_default(),
        artist: edition.map(|e| e.artist.clone()).unwrap_or_default(),
        date: edition.and_then(|e| e.date.clone()),
        disc_number: edition.map(|e| e.disc_number),
        disc_total: edition.map(|e| e.disc_total),
        disc_subtitle: edition.and_then(|e| e.disc_subtitle.clone()),
        genre: None,
        label: edition.and_then(|e| e.label.clone()),
        catalog_number: edition.and_then(|e| e.catalog_number.clone()),
        barcode: edition
            .and_then(|e| e.barcode.clone())
            .or_else(|| disc.barcode.clone()),
        tracks,
    }
}

struct Input {
    field: Entity<Field>,
    _escape: Subscription,
}

impl Input {
    fn new(label: &str, value: Option<String>, cx: &mut Context<DevicesPage>) -> Self {
        let field = cx.new(|cx| {
            let mut field = Field::new(label.to_owned(), cx);
            field.fill(value.unwrap_or_default(), cx);
            field
        });
        let escape = cx.subscribe(&field, |page, _, event: &FieldEvent, cx| {
            if matches!(event, FieldEvent::Escaped) {
                page.close_card();
                cx.notify();
            }
        });
        Self {
            field,
            _escape: escape,
        }
    }

    fn value(&self, cx: &App) -> Option<String> {
        let value = self.field.read(cx).text().trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    fn number(&self, cx: &App) -> Result<Option<u32>, &'static str> {
        self.value(cx)
            .map(|s| {
                s.parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("Use positive whole numbers for disc number and total.")
            })
            .transpose()
    }

    fn draw(&self, cx: &App) -> Div {
        let label = self.field.read(cx).aria_label.clone();
        div()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::dim())
                    .child(label),
            )
            .child(
                div()
                    .mt(px(3.))
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .px(px(9.))
                    .rounded(px(7.))
                    .bg(theme::fill())
                    .border_1()
                    .border_color(theme::line())
                    .child(self.field.clone()),
            )
    }
}

struct Song {
    original: DiscManualTrack,
    title: Input,
    artist: Input,
}

pub(super) struct Editor {
    pub(super) key: Key,
    title: Input,
    artist: Input,
    date: Input,
    number: Input,
    total: Input,
    subtitle: Input,
    genre: Input,
    label: Input,
    catalog: Input,
    barcode: Input,
    tracks: Vec<Song>,
    release: Option<Input>,
    error: Option<&'static str>,
}

impl Editor {
    fn new(
        key: Key,
        meta: DiscManualMetadata,
        resolve: bool,
        cx: &mut Context<DevicesPage>,
    ) -> Self {
        let tracks = meta
            .tracks
            .into_iter()
            .map(|t| {
                let title =
                    Input::new(&format!("Track {:02}", t.number), Some(t.title.clone()), cx);
                let artist = Input::new(&format!("Artist · {:02}", t.number), t.artist.clone(), cx);
                Song {
                    original: t,
                    title,
                    artist,
                }
            })
            .collect();
        Self {
            key,
            tracks,
            title: Input::new("Album", Some(meta.title), cx),
            artist: Input::new("Album artist", Some(meta.artist), cx),
            date: Input::new("Year or date", meta.date, cx),
            number: Input::new("Disc", meta.disc_number.map(|n| n.to_string()), cx),
            total: Input::new("Total discs", meta.disc_total.map(|n| n.to_string()), cx),
            subtitle: Input::new("Disc subtitle", meta.disc_subtitle, cx),
            genre: Input::new("Genre", meta.genre, cx),
            label: Input::new("Label", meta.label, cx),
            catalog: Input::new("Catalog number", meta.catalog_number, cx),
            barcode: Input::new("Barcode", meta.barcode, cx),
            release: resolve
                .then(|| Input::new("MusicBrainz MBID or Discogs release ID", None, cx)),
            error: None,
        }
    }

    fn build(&self, cx: &App) -> Result<DiscManualMetadata, &'static str> {
        let disc_number = self.number.number(cx)?;
        let disc_total = self.total.number(cx)?;
        if disc_number
            .zip(disc_total)
            .is_some_and(|(n, total)| n > total)
        {
            return Err("Disc number exceeds the total.");
        }
        let tracks = self
            .tracks
            .iter()
            .map(|song| {
                Ok(DiscManualTrack {
                    title: song
                        .title
                        .value(cx)
                        .ok_or("Enter a title for each audio track.")?,
                    artist: song.artist.value(cx),
                    ..song.original.clone()
                })
            })
            .collect::<Result<Vec<_>, &'static str>>()?;
        Ok(DiscManualMetadata {
            title: self.title.value(cx).ok_or("Enter an album title.")?,
            artist: self.artist.value(cx).ok_or("Enter an album artist.")?,
            date: self.date.value(cx),
            disc_number,
            disc_total,
            disc_subtitle: self.subtitle.value(cx),
            genre: self.genre.value(cx),
            label: self.label.value(cx),
            catalog_number: self.catalog.value(cx),
            barcode: self.barcode.value(cx),
            tracks,
        })
    }

    pub(super) fn content(&self, cx: &Context<DevicesPage>) -> Div {
        let pair = || div().flex().items_end().gap(px(12.)).flex_none();
        let mut form = div()
            .id("disc-fields")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.));
        if let Some(release) = &self.release {
            let resolve = Button::new("cd-resolve", "Resolve Release ID…", Role::Secondary)
                .compact()
                .on_click(cx.listener(|page, _, window, cx| {
                    page.apply_metadata(true, window, cx);
                }));
            form = form.child(pair().mb(px(6.)).child(release.draw(cx)).child(resolve));
        }
        let form = form
            .child(
                pair()
                    .child(self.title.draw(cx))
                    .child(self.artist.draw(cx)),
            )
            .child(pair().child(self.date.draw(cx)).child(self.genre.draw(cx)))
            .child(
                pair()
                    .child(self.number.draw(cx))
                    .child(self.total.draw(cx))
                    .child(self.subtitle.draw(cx)),
            )
            .child(
                pair()
                    .child(self.label.draw(cx))
                    .child(self.catalog.draw(cx))
                    .child(self.barcode.draw(cx)),
            )
            .children(self.tracks.iter().map(|song| {
                pair()
                    .child(song.title.draw(cx))
                    .child(song.artist.draw(cx))
            }));
        let apply = Button::new("cd-apply", "Apply", Role::Primary)
            .on_click(cx.listener(|page, _, window, cx| page.apply_metadata(false, window, cx)));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(form)
            .child(
                pair()
                    .justify_end()
                    .when_some(self.error, |row, e| {
                        row.child(div().text_color(theme::fail_text()).child(e))
                    })
                    .child(apply),
            )
    }
}

impl DevicesPage {
    pub(super) fn drive_typing(&self, window: &Window, cx: &App) -> bool {
        matches!(self.panel, Some(Panel::Edit(_))) && self.card_focus.contains_focused(window, cx)
    }

    pub(super) fn edit_button(&self, cx: &Context<Self>) -> Button {
        Button::new("cd-edit", "Edit Metadata…", Role::Secondary)
            .on_click(cx.listener(|page, _, window, cx| page.edit_metadata(window, cx)))
    }

    pub(super) fn edit_metadata(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let drives = self.drives.read(cx);
        let Some(item) = drives.shown() else {
            return;
        };
        let key = item.key();
        let Some(disc) = drives.detail(&key).and_then(|d| d.disc.as_ref()) else {
            return;
        };
        let resolve = item.editable();
        if !drives.can_change(&key) || (!resolve && item.state() != &DiscDriveState::Held) {
            return;
        }
        let meta = draft(disc, drives.edition(item, disc), drives.manual(item, disc));
        let editor = Editor::new(item.edit_key(), meta, resolve, cx);
        self.show_panel(Panel::Edit(Box::new(editor)), window, cx);
    }

    fn apply_metadata(&mut self, resolve: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Panel::Edit(editor)) = &mut self.panel else {
            return;
        };
        let drives = self.drives.read(cx);
        let Some(item) = drives
            .shown()
            .filter(|i| i.edit_key() == editor.key && drives.can_change(&i.key()))
            .cloned()
        else {
            return;
        };
        if resolve {
            let Some(id) = editor.release.as_ref().and_then(|input| input.value(cx)) else {
                editor.error = Some("Enter a release ID.");
                cx.notify();
                return;
            };
            let source = if id.bytes().all(|b| b.is_ascii_digit()) {
                DiscLookupSource::Discogs
            } else {
                DiscLookupSource::MusicBrainz
            };
            self.drives.update(cx, |d, cx| {
                d.lookup(
                    item.key(),
                    DiscLookupAction::ResolveRelease,
                    Some((source, id)),
                    cx,
                );
            });
        } else {
            let meta = match editor.build(cx) {
                Ok(meta) => meta,
                Err(error) => {
                    editor.error = Some(error);
                    cx.notify();
                    return;
                }
            };
            self.drives
                .update(cx, |d, cx| d.set_manual(&item, meta, cx));
        }
        self.top = 0.;
        self.close_card_in(true, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::tests::{cd_detail, disc_track};

    #[test]
    fn draft_indexes_mixed_mode_audio_tracks_without_data_offset() {
        let mut detail = cd_detail();
        let disc = detail.disc.as_mut().unwrap_or_else(|| unreachable!());
        let mut data = disc_track();
        data.number = 1;
        data.is_data = true;
        let mut track2 = disc_track();
        track2.number = 2;
        let mut track3 = disc_track();
        track3.number = 3;
        disc.tracks = vec![data, track2, track3];
        let edition = disc.editions.get_mut(1).unwrap_or_else(|| unreachable!());
        edition.titles = vec!["First Audio".into(), "Second Audio".into()];
        edition.track_artists = vec!["Artist A".into(), "Artist B".into()];

        let meta = draft(disc, disc.editions.get(1), None);
        let [first, second] = meta.tracks.as_slice() else {
            unreachable!("expected two audio tracks");
        };
        assert_eq!(first.number, 2);
        assert_eq!(first.title, "First Audio");
        assert_eq!(first.artist.as_deref(), Some("Artist A"));
        assert_eq!(second.number, 3);
        assert_eq!(second.title, "Second Audio");
        assert_eq!(second.artist.as_deref(), Some("Artist B"));
    }
}
