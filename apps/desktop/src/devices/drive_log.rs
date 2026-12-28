//! A log is one document, even when it spans several UTF-8 pages.
#![forbid(unsafe_code)]

use gpui::{ClipboardItem, Context, Div, ParentElement, Styled, Task, Window, div, px};
use gpui::{InteractiveElement as _, StatefulInteractiveElement as _};
use ritornel_contract::methods::DiscsLog;
use ritornel_contract::{DiscLogIntegrity, DiscLogPage, DiscLogParams};

use super::DevicesPage;
use super::drive_menu::Panel;
use crate::button::{Button, Role};
use crate::theme::{self, Status};

#[derive(Default)]
pub(super) struct Log {
    text: String,
    checksum: Option<(String, DiscLogIntegrity, u32)>,
    error: Option<String>,
    read: Option<Task<()>>,
}

impl Log {
    fn append(&mut self, page: DiscLogPage) -> Result<Option<u32>, String> {
        let checksum = (page.blake3, page.integrity, page.total_bytes);
        let end = self.text.len().saturating_add(page.text.len());
        if self.checksum.as_ref().is_some_and(|old| *old != checksum)
            || page.offset_bytes as usize != self.text.len()
            || end != page.next_offset_bytes.unwrap_or(page.total_bytes) as usize
            || end > page.total_bytes as usize
            || (page.next_offset_bytes.is_some() && page.text.is_empty())
        {
            return Err("The log changed. Reopen the log to read the latest copy.".into());
        }
        self.checksum = Some(checksum);
        self.text.push_str(&page.text);
        Ok(page.next_offset_bytes)
    }

    pub(super) fn content(&self, cx: &Context<DevicesPage>) -> Div {
        let mut body = div().flex().flex_col().flex_1().min_h_0().gap(px(12.));
        if let Some(error) = &self.error {
            return body.child(div().text_color(theme::fail_text()).child(error.clone()));
        }
        if self.read.is_some() && self.checksum.is_none() {
            return body.child(div().text_color(theme::dim()).child("Loading…"));
        }
        if let Some((hash, integrity, _)) = &self.checksum {
            let (tone, words) = match integrity {
                DiscLogIntegrity::Valid => (Status::Ok, "Checksum valid"),
                DiscLogIntegrity::Invalid => (Status::Fail, "Checksum invalid"),
                DiscLogIntegrity::MissingChecksum => (Status::Quiet, "No checksum"),
                _ => (Status::Quiet, "Unknown checksum"),
            };
            let copy = Button::new("copy-log", "Copy Log", Role::Secondary)
                .disabled(self.read.is_some())
                .compact()
                .on_click(cx.listener(|page, _, _, cx| {
                    if let Some(Panel::Log(log)) = &page.panel {
                        cx.write_to_clipboard(ClipboardItem::new_string(log.text.clone()));
                    }
                }));
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(super::chrome::pill(tone).child(words))
                    .child(
                        div()
                            .flex_1()
                            .text_color(theme::dim())
                            .child(format!("BLAKE3 {}", hash.get(..12).unwrap_or(hash))),
                    )
                    .child(copy),
            );
        }
        let text = div()
            .id("cd-log-text")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .font_family(crate::platform::MONO_FONT)
            .text_size(px(12.5))
            .line_height(px(18.))
            .whitespace_nowrap()
            .child(self.text.clone());
        body.child(text)
    }
}

impl DevicesPage {
    pub(super) fn log_button(&self, button: &'static str, id: &str, cx: &Context<Self>) -> Button {
        let id = id.to_owned();
        Button::new(button, "View Log", Role::Secondary)
            .on_click(cx.listener(move |page, _, window, cx| page.open_log(id.clone(), window, cx)))
    }

    pub(super) fn open_log(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(net) = self.drives.read(cx).net.clone() else {
            return;
        };
        let read = cx.spawn(async move |this, cx| {
            let mut offset_bytes = None;
            loop {
                let client = net.client.clone();
                let params = DiscLogParams {
                    rip_id: id.clone(),
                    offset_bytes,
                    limit_bytes: None,
                };
                let reply = net
                    .rt()
                    .spawn(async move { client.call::<DiscsLog>(&params).await })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()));
                let Ok(Some(next)) = this.update(cx, |page, cx| {
                    let Some(Panel::Log(log)) = &mut page.panel else {
                        return None;
                    };
                    let next = reply
                        .and_then(|page| log.append(page))
                        .unwrap_or_else(|error| {
                            log.error = Some(error);
                            None
                        });
                    if next.is_none() {
                        log.read = None;
                    }
                    cx.notify();
                    next
                }) else {
                    break;
                };
                offset_bytes = Some(next);
            }
        });
        self.show_panel(
            Panel::Log(Log {
                read: Some(read),
                ..Log::default()
            }),
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(offset: u32, text: &str, next: Option<u32>) -> DiscLogPage {
        DiscLogPage {
            offset_bytes: offset,
            text: text.into(),
            total_bytes: 5,
            next_offset_bytes: next,
            blake3: "abc".into(),
            integrity: DiscLogIntegrity::Valid,
        }
    }

    #[test]
    fn pages_advance_by_utf8_bytes() {
        let mut log = Log::default();
        let Ok(Some(next)) = log.append(page(0, "Å", Some(2))) else {
            unreachable!()
        };
        assert_eq!(log.append(page(next, "BCD", None)), Ok(None));
        assert_eq!(log.text, "ÅBCD");
    }

    #[test]
    fn stalled_or_changed_log_stops() {
        let mut log = Log::default();
        assert!(log.append(page(0, "", Some(0))).is_err());
        assert_eq!(log.append(page(0, "a", Some(1))), Ok(Some(1)));
        let mut next = page(1, "bcde", None);
        next.blake3 = "other".into();
        assert!(log.append(next).is_err());
    }
}
