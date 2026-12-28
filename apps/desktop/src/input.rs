// Derived from Zed's GPUI example `crates/gpui/examples/input.rs`
// (https://github.com/zed-industries/zed), and changed for this app: its
// state renamed, movement and deletion by word, the field's events, and
// the app's styling. What is Zed's stays under the Apache License 2.0
// (LICENSES/Apache-2.0.txt); the rest is under this project's (LICENSE).
//
// Copyright 2022 - 2025 Zed Industries, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A field of one line of text, for search: GPUI has none of its own, and
//! this is Zed's GPUI example (`examples/input.rs`) made the app's. It
//! takes typing through the system's input handler, so accents, dead keys
//! and input methods work as in any Mac field; it selects with the pointer
//! and Shift, and cuts, copies and pastes through the system's clipboard.
//! The arrows up and down, Return and Esc are not its own: it says so
//! (`FieldEvent`), for what it searches to act on.

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, InteractiveElement,
    IntoElement, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PaintQuad, ParentElement, Pixels, Point, Render, ShapedLine, SharedString,
    StatefulInteractiveElement, Style, Styled, TextRun, UTF16Selection, UnderlineStyle, Window,
    actions, div, fill, point, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;

actions!(
    field,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DeleteWordLeft,
        DeleteToStart,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Up,
        Down,
        Enter,
        Escape,
    ]
);

/// The keys a field takes, as the system's own fields do (`platform::KEYS`).
pub(crate) fn bind_keys(cx: &mut App) {
    use crate::frame::{key, keys};
    let here = Some("Field");
    let system = crate::platform::KEYS;
    let mut bindings: Vec<KeyBinding> = vec![KeyBinding::new("backspace", Backspace, here)];
    bindings.extend(keys(system.delete_word_left, DeleteWordLeft, here));
    bindings.extend(keys(system.delete_to_start, DeleteToStart, here));
    bindings.extend([
        KeyBinding::new("delete", Delete, here),
        KeyBinding::new("left", Left, here),
        KeyBinding::new("right", Right, here),
    ]);
    bindings.extend(keys(system.word_left, WordLeft, here));
    bindings.extend(keys(system.word_right, WordRight, here));
    bindings.extend([
        KeyBinding::new("shift-left", SelectLeft, here),
        KeyBinding::new("shift-right", SelectRight, here),
    ]);
    bindings.extend(keys(system.select_word_left, SelectWordLeft, here));
    bindings.extend(keys(system.select_word_right, SelectWordRight, here));
    bindings.extend(key("secondary-a", SelectAll, here, cx));
    bindings.extend([
        KeyBinding::new("home", Home, here),
        KeyBinding::new("end", End, here),
    ]);
    bindings.extend(keys(system.line_start, Home, here));
    bindings.extend(keys(system.line_end, End, here));
    bindings.extend(keys(system.select_line_start, SelectHome, here));
    bindings.extend(keys(system.select_line_end, SelectEnd, here));
    bindings.extend(key("secondary-v", Paste, here, cx));
    bindings.extend(key("secondary-c", Copy, here, cx));
    bindings.extend(key("secondary-x", Cut, here, cx));
    bindings.extend(keys(system.character_palette, ShowCharacterPalette, here));
    bindings.extend([
        KeyBinding::new("up", Up, here),
        KeyBinding::new("down", Down, here),
        KeyBinding::new("enter", Enter, here),
        KeyBinding::new("escape", Escape, here),
    ]);
    cx.bind_keys(bindings);
}

/// What a field tells what it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldEvent {
    /// The text is now this.
    Changed(SharedString),
    /// The arrows: up is -1, down 1.
    Moved(i32),
    Entered,
    Escaped,
}

pub(crate) struct Field {
    focus: FocusHandle,
    content: SharedString,
    committed: SharedString,
    placeholder: SharedString,
    pub(crate) aria_label: SharedString,
    selected: Range<usize>,
    reversed: bool,
    marked: Option<Range<usize>>,
    finished_on_blur: Option<Range<usize>>,
    pending_discard: bool,
    last_line: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    last_style: Option<(gpui::Font, Pixels)>,
    selecting: bool,
    blur: Option<(gpui::AnyWindowHandle, gpui::Subscription)>,
    /// Whether it holds a secret, which is neither shown nor copied.
    is_secret: bool,
}

impl EventEmitter<FieldEvent> for Field {}

impl Focusable for Field {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Field {
    pub(crate) fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        let placeholder = placeholder.into();
        Self {
            focus: cx.focus_handle().tab_stop(true),
            content: SharedString::default(),
            committed: SharedString::default(),
            aria_label: placeholder.clone(),
            placeholder,
            selected: 0..0,
            reversed: false,
            marked: None,
            finished_on_blur: None,
            pending_discard: false,
            last_line: None,
            last_bounds: None,
            last_style: None,
            selecting: false,
            blur: None,
            is_secret: false,
        }
    }

    /// The same for a secret, such as a token.
    pub(crate) fn secret(mut self) -> Self {
        self.is_secret = true;
        self
    }

    /// The text as it is drawn: that of a secret is a star for each byte, so that each
    /// place in the one is the same place in the other.
    fn drawn(&self) -> SharedString {
        if self.is_secret {
            return "*".repeat(self.content.len()).into();
        }
        self.content.clone()
    }

    pub(crate) fn focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    /// Takes the keys, with what is in it selected, as ⌘F does.
    pub(crate) fn focus_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.selected = 0..self.content.len();
        self.reversed = false;
        self.finished_on_blur = None;
        cx.notify();
    }

    /// Puts `text` in it, as it is before anyone types.
    pub(crate) fn fill(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.content = text.into();
        self.committed = self.content.clone();
        let end = self.content.len();
        self.selected = end..end;
        self.reversed = false;
        if self.marked.take().is_some() {
            self.discard_on_window(cx);
        }
        self.finished_on_blur = None;
        cx.notify();
    }

    pub(crate) fn text(&self) -> &SharedString {
        &self.content
    }

    /// Last committed text, excluding any uncommitted IME preedit.
    pub(crate) fn committed_text(&self) -> &SharedString {
        &self.committed
    }

    /// Empties it, and says so.
    pub(crate) fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.content.is_empty() && self.marked.is_none() {
            return;
        }
        let had_marked = self.marked.take().is_some();
        self.content = SharedString::default();
        self.committed = SharedString::default();
        self.selected = 0..0;
        self.reversed = false;
        self.finished_on_blur = None;
        if had_marked {
            crate::platform::discard_marked_text(window);
        }
        window.notify_text_input_changed(&self.focus);
        cx.emit(FieldEvent::Changed(self.content.clone()));
        cx.notify();
    }

    /// Clears the field without emitting a change event or needing a window handle
    /// (used when an external host dismisses Search or a view drops the field).
    pub(crate) fn clear_quiet(&mut self, cx: &mut Context<Self>) {
        if self.content.is_empty() && self.marked.is_none() {
            return;
        }
        if self.marked.take().is_some() {
            self.discard_on_window(cx);
        }
        self.content = SharedString::default();
        self.committed = SharedString::default();
        self.selected = 0..0;
        self.reversed = false;
        self.finished_on_blur = None;
        cx.notify();
    }

    /// Discards the OS IME session through the window that last rendered this
    /// field when no `&Window` is at hand (or queues a deferred update if that
    /// window is currently borrowed).
    fn discard_on_window(&mut self, cx: &mut Context<Self>) {
        let Some((handle, _)) = &self.blur else {
            self.pending_discard = true;
            return;
        };
        let handle = *handle;
        if handle
            .update(cx, |_, window, _| {
                crate::platform::discard_marked_text(window);
            })
            .is_err()
        {
            cx.spawn(async move |_, cx| {
                let _ = handle.update(cx, |_, window, _| {
                    crate::platform::discard_marked_text(window);
                });
            })
            .detach();
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.committed = self.content.clone();
        cx.emit(FieldEvent::Changed(self.content.clone()));
        cx.notify();
    }

    /// Finalizes any active IME preedit when focus leaves the field and tells
    /// the OS input context to discard its session so its candidate window
    /// closes and its marked text is not committed a second time on refocus.
    fn finish_composition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(range) = self.marked.take() {
            self.finished_on_blur = Some(range);
            crate::platform::discard_marked_text(window);
            window.notify_text_input_changed(&self.focus);
            self.changed(cx);
        }
    }

    fn current_line(&self) -> Option<&ShapedLine> {
        self.last_line
            .as_ref()
            .filter(|line| line.text == self.drawn())
    }

    /// Shapes the current text on demand when `bounds_for_range` runs after an
    /// IME update before the next frame has painted.
    fn shape_current_line(&self, window: &Window) -> Option<ShapedLine> {
        let (font, size_px) = self.last_style.clone()?;
        let run = TextRun {
            len: self.content.len(),
            font,
            color: theme::ink().into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        Some(
            window
                .text_system()
                .shape_line(self.drawn(), size_px, &[run], None),
        )
    }

    fn with_current_line<R>(
        &self,
        window: &Window,
        read: impl FnOnce(&ShapedLine) -> R,
    ) -> Option<R> {
        if let Some(line) = self.current_line() {
            return Some(read(line));
        }
        if self.content.is_empty() {
            return None;
        }
        let line = self.shape_current_line(window)?;
        Some(read(&line))
    }

    fn bounds_with_line(
        line: &ShapedLine,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
    ) -> Bounds<Pixels> {
        if let Some(union) = selection_rects(line, range.clone(), bounds)
            .into_iter()
            .reduce(|a, b| a.union(&b))
        {
            return union;
        }
        Bounds::from_corners(
            point(bounds.left() + line.x_for_index(range.start), bounds.top()),
            point(bounds.left() + line.x_for_index(range.end), bounds.bottom()),
        )
    }

    /// Drops our local marked/blur state before an application-driven edit
    /// (`backspace`, `delete`, `paste`, `cut`) so the edit acts on `selected`,
    /// the OS input context stays in sync, and deliberate edits are never
    /// deduplicated as stale commits.
    fn prepare_local_edit(&mut self, window: &Window) {
        self.finished_on_blur = None;
        if self.marked.take().is_some() {
            crate::platform::discard_marked_text(window);
        }
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            self.move_to(self.previous_boundary(self.cursor()), window, cx);
        } else {
            self.move_to(self.selected.start, window, cx);
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            self.move_to(self.next_boundary(self.selected.end), window, cx);
        } else {
            self.move_to(self.selected.end, window, cx);
        }
    }

    fn word_left(&mut self, _: &WordLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word(self.cursor()), window, cx);
    }

    fn word_right(&mut self, _: &WordRight, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word(self.cursor()), window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor()), window, cx);
    }

    fn select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.previous_word(self.cursor()), window, cx);
    }

    fn select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.next_word(self.cursor()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), window, cx);
    }

    fn select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, window, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            let previous = self.previous_boundary(self.cursor());
            if previous == self.cursor() {
                return;
            }
            self.select_to(previous, window, cx);
        }
        self.prepare_local_edit(window);
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_word_left(
        &mut self,
        _: &DeleteWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.is_empty() {
            self.select_to(self.previous_word(self.cursor()), window, cx);
        }
        self.prepare_local_edit(window);
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_start(&mut self, _: &DeleteToStart, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            self.select_to(0, window, cx);
        }
        self.prepare_local_edit(window);
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            let next = self.next_boundary(self.cursor());
            if next == self.cursor() {
                return;
            }
            self.select_to(next, window, cx);
        }
        self.prepare_local_edit(window);
        self.replace_text_in_range(None, "", window, cx);
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        cx.emit(FieldEvent::Moved(-1));
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        cx.emit(FieldEvent::Moved(1));
    }

    fn enter(&mut self, _: &Enter, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        cx.emit(FieldEvent::Entered);
    }

    fn escape(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        cx.emit(FieldEvent::Escaped);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selecting = true;
        window.focus(&self.focus, cx);
        let at = self.index_for(event.position);
        if event.modifiers.shift {
            self.select_to(at, window, cx);
        } else if event.click_count >= 2 {
            // A double click selects all of it, as the field is short.
            self.selected = 0..self.content.len();
            self.finished_on_blur = None;
            cx.notify();
        } else {
            self.move_to(at, window, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selecting {
            self.select_to(self.index_for(event.position), window, cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.prepare_local_edit(window);
            self.replace_text_in_range(None, &text.replace('\n', " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_secret {
            return;
        }
        if let Some(text) = self
            .content
            .get(self.selected.clone())
            .filter(|text| !text.is_empty())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_secret {
            return;
        }
        if let Some(text) = self
            .content
            .get(self.selected.clone())
            .filter(|text| !text.is_empty())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
            self.prepare_local_edit(window);
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selected != (offset..offset) {
            self.finished_on_blur = None;
        }
        self.selected = offset..offset;
        self.reversed = false;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn cursor(&self) -> usize {
        if self.reversed {
            self.selected.start
        } else {
            self.selected.end
        }
    }

    fn index_for(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_line.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        // What is drawn of a secret can be pointed at within a character of it.
        let at = line.closest_index_for_x(position.x - bounds.left());
        self.content.floor_char_boundary(at)
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.finished_on_blur = None;
        if self.reversed {
            self.selected.start = offset;
        } else {
            self.selected.end = offset;
        }
        if self.selected.end < self.selected.start {
            self.reversed = !self.reversed;
            self.selected = self.selected.end..self.selected.start;
        }
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for character in self.content.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += character.len_utf16();
            utf8 += character.len_utf8();
        }
        utf8
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for character in self.content.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += character.len_utf8();
            utf16 += character.len_utf16();
        }
        utf16
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(at, _)| (at < offset).then_some(at))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(at, _)| (at > offset).then_some(at))
            .unwrap_or(self.content.len())
    }

    fn previous_word(&self, offset: usize) -> usize {
        self.content
            .unicode_word_indices()
            .rev()
            .find_map(|(at, _)| (at < offset).then_some(at))
            .unwrap_or(0)
    }

    fn next_word(&self, offset: usize) -> usize {
        self.content
            .unicode_word_indices()
            .find_map(|(at, word)| (at + word.len() > offset).then_some(at + word.len()))
            .unwrap_or(self.content.len())
    }

    /// The text with `new` in place of `range`, and where the cursor goes.
    fn spliced(&self, range: &Range<usize>, new: &str) -> SharedString {
        let before = self.content.get(..range.start).unwrap_or_default();
        let after = self.content.get(range.end..).unwrap_or_default();
        format!("{before}{new}{after}").into()
    }
}

impl EntityInputHandler for Field {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        let actual = actual_range.insert(self.range_to_utf16(&range));
        if self.is_secret {
            // As long as the system takes it to be.
            return Some("*".repeat(actual.len()));
        }
        self.content.get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected),
            reversed: self.reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected = self.range_from_utf16(&range_utf16);
        self.reversed = false;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finished_on_blur = None;
        let had_marked = self.marked.take().is_some();
        window.notify_text_input_changed(&self.focus);
        if had_marked {
            self.changed(cx);
        } else {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let blur_range = self.finished_on_blur.take();
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked.clone())
            .or_else(|| {
                blur_range.filter(|range| self.content.get(range.clone()) == Some(new_text))
            })
            .unwrap_or(self.selected.clone());
        self.content = self.spliced(&range, new_text);
        let at = range.start + new_text.len();
        self.selected = at..at;
        self.reversed = false;
        self.marked = None;
        window.notify_text_input_changed(&self.focus);
        self.changed(cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finished_on_blur = None;
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked.clone())
            .unwrap_or(self.selected.clone());
        self.content = self.spliced(&range, new_text);
        self.marked = (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        let start_utf16 = self.offset_to_utf16(range.start);
        let length_utf16 = new_text.encode_utf16().count();
        self.selected = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(start_utf16 + selected.start.min(length_utf16)
                        ..start_utf16 + selected.end.min(length_utf16)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.reversed = false;
        window.notify_text_input_changed(&self.focus);
        if self.marked.is_none() {
            self.changed(cx);
        } else {
            cx.notify();
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        if let Some(rect) =
            self.with_current_line(window, |line| Self::bounds_with_line(line, range, bounds))
        {
            return Some(rect);
        }
        self.content
            .is_empty()
            .then(|| Bounds::new(bounds.origin, size(px(1.5), bounds.size.height)))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        self.with_current_line(window, |line| selection_rects(line, range, bounds))
            .unwrap_or_default()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&point)?;
        let line = self.current_line()?;
        Some(self.offset_to_utf16(line.closest_index_for_x(local.x)))
    }
}

/// Visual rectangles covering `range` on `layout`, split across visual runs
/// when mixed LTR/RTL shaping puts selected clusters in disjoint segments.
/// Rectangles are ordered by their earliest logical byte so the first contains
/// `range.start` and the last contains `range.end`.
fn selection_rects(
    layout: &gpui::LineLayout,
    range: Range<usize>,
    bounds: Bounds<Pixels>,
) -> Vec<Bounds<Pixels>> {
    if range.is_empty() || layout.runs.is_empty() {
        return Vec::new();
    }
    // Consecutive glyphs sharing `index` belong to the same shaped cluster
    // (for example a base character and combining marks); keep the cluster's
    // starting x so mark offsets do not split or shift the span.
    let mut clusters: Vec<(usize, Pixels)> = Vec::new();
    for run in &layout.runs {
        for glyph in &run.glyphs {
            if clusters.last().is_none_or(|(idx, _)| *idx != glyph.index) {
                clusters.push((glyph.index, glyph.position.x));
            }
        }
    }
    if clusters.is_empty() {
        return Vec::new();
    }
    let mut logical: Vec<usize> = clusters.iter().map(|(idx, _)| *idx).collect();
    logical.sort_unstable();
    logical.dedup();

    let mut spans: Vec<(usize, Pixels, Pixels)> = Vec::new();
    for (i, &(idx, x)) in clusters.iter().enumerate() {
        let next_logical = logical.partition_point(|&entry| entry <= idx);
        let end_byte = logical.get(next_logical).copied().unwrap_or(layout.len);
        if idx >= range.end || range.start >= end_byte {
            continue;
        }
        let next_x = clusters.get(i + 1).map_or(layout.width, |&(_, nx)| nx);
        let left = x.clamp(px(0.), layout.width);
        let right = next_x.clamp(px(0.), layout.width);
        if right <= left {
            continue;
        }
        if let Some(last) = spans.last_mut()
            && left <= last.2
            && right >= last.1
        {
            last.0 = last.0.min(idx);
            last.1 = last.1.min(left);
            last.2 = last.2.max(right);
        } else {
            spans.push((idx, left, right));
        }
    }
    spans.sort_by_key(|(min_idx, _, _)| *min_idx);
    spans
        .into_iter()
        .map(|(_, left, right)| {
            Bounds::from_corners(
                point(bounds.left() + left, bounds.top()),
                point(bounds.left() + right, bounds.bottom()),
            )
        })
        .collect()
}

/// The line of text itself, with its caret and selection.
struct Text {
    field: gpui::Entity<Field>,
}

struct Prepainted {
    line: Option<ShapedLine>,
    style: Option<(gpui::Font, Pixels)>,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
}

impl gpui::Element for Text {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let field = self.field.read(cx);
        let content = field.drawn();
        let selected = field.selected.clone();
        let cursor = field.cursor();
        let style = window.text_style();
        let (shown, color) = if content.is_empty() {
            (field.placeholder.clone(), theme::faint().into())
        } else {
            (content, theme::ink().into())
        };
        let font = style.font();
        let run = TextRun {
            len: shown.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match field.marked.as_ref() {
            Some(marked) => [
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: shown.len().saturating_sub(marked.end),
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
            None => vec![run],
        };
        let size_px = style.font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(shown, size_px, &runs, None);
        let (selection, cursor) = if selected.is_empty() || field.content.is_empty() {
            let x = if field.content.is_empty() {
                px(0.)
            } else {
                line.x_for_index(cursor)
            };
            // The caret, a point and a half wide, in the ink.
            let height = size_px * 1.2;
            let top = bounds.top() + (bounds.size.height - height) / 2.;
            (
                Vec::new(),
                Some(fill(
                    Bounds::new(point(bounds.left() + x, top), size(px(1.5), height)),
                    theme::ink(),
                )),
            )
        } else {
            let color = gpui::Rgba {
                a: 0.35,
                ..theme::acc()
            };
            (
                selection_rects(&line, selected, bounds)
                    .into_iter()
                    .map(|rect| fill(rect, color))
                    .collect(),
                None,
            )
        };
        Prepainted {
            line: Some(line),
            style: Some((font, size_px)),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepainted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.field.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.field.clone()),
            cx,
        );
        for selection in prepainted.selection.drain(..) {
            window.paint_quad(selection);
        }
        let Some(line) = prepainted.line.take() else {
            return;
        };
        let _ = line.paint(
            bounds.origin,
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        );
        if focus.is_focused(window)
            && let Some(cursor) = prepainted.cursor.take()
        {
            window.paint_quad(cursor);
        }
        self.field.update(cx, |field, _| {
            field.last_line = Some(line);
            field.last_bounds = Some(bounds);
            field.last_style = prepainted.style.take();
        });
    }
}

impl Render for Field {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = window.window_handle();
        if self
            .blur
            .as_ref()
            .is_none_or(|(saved, _)| saved.window_id() != handle.window_id())
        {
            self.blur = Some((
                handle,
                cx.on_blur(&self.focus, window, Self::finish_composition),
            ));
        }
        if std::mem::take(&mut self.pending_discard) {
            crate::platform::discard_marked_text(window);
        }
        if self.marked.is_some() && !self.focus.is_focused(window) {
            self.finish_composition(window, cx);
        }
        div()
            .id("field")
            .role(gpui::Role::TextInput)
            .aria_label(self.aria_label.clone())
            .aria_placeholder(self.placeholder.clone())
            .aria_value(self.drawn())
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .overflow_hidden()
            .key_context("Field")
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_to_start))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::escape))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .child(Text { field: cx.entity() })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, FontId, GlyphId, LineLayout, ShapedGlyph, ShapedRun};

    use super::*;

    fn glyph(index: usize, x: f32) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(1),
            position: point(px(x), px(0.)),
            index,
            is_emoji: false,
        }
    }

    fn layout(len: usize, width: f32, glyphs: Vec<ShapedGlyph>) -> LineLayout {
        LineLayout {
            font_size: px(14.),
            width: px(width),
            ascent: px(11.),
            descent: px(3.),
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs,
            }],
            len,
        }
    }

    #[test]
    fn selection_rects_handles_ltr_rtl_and_mixed_bidi_runs() {
        let bounds = Bounds::new(point(px(100.), px(20.)), size(px(200.), px(18.)));

        // Pure LTR: "hello" (5 bytes, 10px per glyph).
        let ltr = layout(5, 50., (0..5).map(|i| glyph(i, (i * 10) as f32)).collect());
        assert_eq!(
            selection_rects(&ltr, 1..4, bounds),
            vec![Bounds::from_corners(
                point(px(110.), px(20.)),
                point(px(140.), px(38.)),
            )]
        );

        // Pure RTL: 4 two-byte letters laid out right-to-left (indices 6, 4, 2, 0).
        let rtl = layout(
            8,
            40.,
            vec![glyph(6, 0.), glyph(4, 10.), glyph(2, 20.), glyph(0, 30.)],
        );
        // Selecting logical 0..4 covers the rightmost two glyphs [20, 40].
        assert_eq!(
            selection_rects(&rtl, 0..4, bounds),
            vec![Bounds::from_corners(
                point(px(120.), px(20.)),
                point(px(140.), px(38.)),
            )]
        );

        // Mixed LTR + RTL + LTR: "abc " (0..4) + 4 two-byte RTL letters (4..12) + " def" (12..16).
        // Visual order:
        // a(0) b(1) c(2) ' '(3) rtl3(10) rtl2(8) rtl1(6) rtl0(4) ' '(12) d(13) e(14) f(15)
        let mixed = layout(
            16,
            120.,
            vec![
                glyph(0, 0.),
                glyph(1, 10.),
                glyph(2, 20.),
                glyph(3, 30.),
                glyph(10, 40.),
                glyph(8, 50.),
                glyph(6, 60.),
                glyph(4, 70.),
                glyph(12, 80.),
                glyph(13, 90.),
                glyph(14, 100.),
                glyph(15, 110.),
            ],
        );
        // Selecting logical 1..8 selects "bc " at [10, 40] and rtl0..rtl1 at [60, 80],
        // leaving unselected rtl3..rtl2 at [40, 60] uncovered.
        assert_eq!(
            selection_rects(&mixed, 1..8, bounds),
            vec![
                Bounds::from_corners(point(px(110.), px(20.)), point(px(140.), px(38.))),
                Bounds::from_corners(point(px(160.), px(20.)), point(px(180.), px(38.))),
            ]
        );
    }

    #[test]
    fn selection_rects_handles_combining_marks_and_ligatures() {
        let bounds = Bounds::new(point(px(10.), px(0.)), size(px(100.), px(16.)));
        // Base at byte 0 (x=0) with a combining mark sharing byte 0 at a negative offset,
        // followed by a two-byte ligature at byte 3..5 (x=10) and a final char at byte 5 (x=24).
        let line = layout(
            6,
            34.,
            vec![glyph(0, 0.), glyph(0, -2.), glyph(3, 10.), glyph(5, 24.)],
        );
        assert_eq!(
            selection_rects(&line, 0..3, bounds),
            vec![Bounds::from_corners(
                point(px(10.), px(0.)),
                point(px(20.), px(16.)),
            )]
        );
        // Selecting the second byte of the ligature still highlights its glyph.
        assert_eq!(
            selection_rects(&line, 4..5, bounds),
            vec![Bounds::from_corners(
                point(px(20.), px(0.)),
                point(px(34.), px(16.)),
            )]
        );
        assert!(selection_rects(&line, 2..2, bounds).is_empty());
    }

    #[gpui::test]
    fn secret_is_neither_drawn_nor_copied(cx: &mut gpui::TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| Field::new("Token", cx).secret());
        cx.write_to_clipboard(ClipboardItem::new_string("before".to_owned()));
        field.update_in(cx, |field, window, cx| {
            field.fill("Tïn", cx);
            assert_eq!(field.drawn(), "****");
            field.select_all(&SelectAll, window, cx);
            field.copy(&Copy, window, cx);
            field.cut(&Cut, window, cx);
            assert_eq!(field.text(), "Tïn");
            let read = field.text_for_range(0..3, &mut None, window, cx);
            assert_eq!(read.as_deref(), Some("***"));
        });
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("before"));
    }

    /// "ï" is drawn as two stars, and nothing is typed between them.
    #[gpui::test]
    fn pointing_at_a_secret_splits_no_character(cx: &mut gpui::TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| {
            let mut field = Field::new("Token", cx).secret();
            field.fill("Tïn", cx);
            field
        });
        assert!(cx.refresh().is_ok());
        field.update_in(cx, |field, window, cx| {
            let (Some(bounds), Some(line)) = (field.last_bounds, field.last_line.as_ref()) else {
                unreachable!("it was painted");
            };
            let within = point(bounds.left() + line.x_for_index(2), bounds.center().y);
            assert_eq!(line.closest_index_for_x(within.x - bounds.left()), 2);
            let at = field.index_for(within);
            assert_eq!(at, 1);
            field.move_to(at, window, cx);
            field.replace_text_in_range(None, "i", window, cx);
            assert_eq!(field.text(), "Tiïn");
        });
    }

    #[gpui::test]
    fn ime_preedit_gates_changed_and_navigation_until_commit(cx: &mut gpui::TestAppContext) {
        let events: Rc<RefCell<Vec<FieldEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        let (field, cx) = cx.add_window_view(|_, cx| {
            let field = Field::new("Search", cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_, _, event: &FieldEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
            field
        });

        // Start and update IME preedit: no Changed event, and Up/Down/Enter/Escape are gated.
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.replace_and_mark_text_in_range(None, "ni", None, window, cx);
            assert_eq!(field.text().as_ref(), "ni");
            assert_eq!(field.marked_text_range(window, cx), Some(0..2));
            field.up(&Up, window, cx);
            field.down(&Down, window, cx);
            field.enter(&Enter, window, cx);
            field.escape(&Escape, window, cx);
            field.replace_and_mark_text_in_range(None, "nihon", None, window, cx);
            assert_eq!(field.marked_text_range(window, cx), Some(0..5));
        });
        assert!(events.borrow().is_empty());

        // Committing via unmark_text emits Changed once and restores Up/Down/Enter/Escape.
        field.update_in(cx, |field, window, cx| {
            field.unmark_text(window, cx);
            assert_eq!(field.marked_text_range(window, cx), None);
            field.up(&Up, window, cx);
            field.down(&Down, window, cx);
            field.enter(&Enter, window, cx);
            field.escape(&Escape, window, cx);
        });
        assert_eq!(
            *events.borrow(),
            vec![
                FieldEvent::Changed("nihon".into()),
                FieldEvent::Moved(-1),
                FieldEvent::Moved(1),
                FieldEvent::Entered,
                FieldEvent::Escaped,
            ]
        );
        events.borrow_mut().clear();

        // Second cycle: preedit suppresses Changed, then replace_text_in_range commits it.
        field.update_in(cx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "ka", None, window, cx);
            assert!(field.marked.is_some());
        });
        assert!(events.borrow().is_empty());

        field.update_in(cx, |field, window, cx| {
            field.replace_text_in_range(None, "か", window, cx);
            assert!(field.marked.is_none());
        });
        assert_eq!(
            *events.borrow(),
            vec![FieldEvent::Changed("nihonか".into())]
        );
        events.borrow_mut().clear();

        // Third cycle: cancelling preedit with empty text clears marked and emits Changed.
        field.update_in(cx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "x", None, window, cx);
            assert!(field.marked.is_some());
        });
        assert!(events.borrow().is_empty());

        field.update_in(cx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "", None, window, cx);
            assert!(field.marked.is_none());
        });
        assert_eq!(
            *events.borrow(),
            vec![FieldEvent::Changed("nihonか".into())]
        );
    }

    #[gpui::test]
    fn field_selection_and_ime_bounds_match_painted_line(cx: &mut gpui::TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| {
            let mut field = Field::new("Search", cx);
            field.fill("hello", cx);
            field
        });
        assert!(cx.refresh().is_ok());

        field.update_in(cx, |field, window, cx| {
            assert!(field.last_bounds.is_some());
            let Some(bounds) = field.last_bounds else {
                return;
            };
            let rects = field.selection_bounds_for_range(1..4, bounds, window, cx);
            assert_eq!(rects.len(), 1);
            let Some(first) = rects.first().copied() else {
                return;
            };
            assert!(first.size.width > px(0.));
            assert_eq!(
                field.bounds_for_range(1..4, bounds, window, cx),
                Some(first)
            );
            assert!(
                field
                    .selection_bounds_for_range(2..2, bounds, window, cx)
                    .is_empty()
            );
            let caret = field.bounds_for_range(2..2, bounds, window, cx);
            assert!(caret.is_some_and(|rect| rect.size.width == px(0.)));
        });
    }

    #[gpui::test]
    fn blur_clears_stale_marked_text_and_restores_keys(cx: &mut gpui::TestAppContext) {
        struct Host {
            field: gpui::Entity<Field>,
            other: FocusHandle,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(self.field.clone())
                    .child(div().track_focus(&self.other))
            }
        }

        let events: Rc<RefCell<Vec<FieldEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        let (host, cx) = cx.add_window_view(|_, cx| {
            let field = cx.new(|cx| Field::new("Filter", cx));
            cx.subscribe(&field, move |_, _, event: &FieldEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
            Host {
                field,
                other: cx.focus_handle(),
            }
        });
        assert!(cx.refresh().is_ok());

        let (field, other) = host.read_with(cx, |h, _| (h.field.clone(), h.other.clone()));
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.replace_and_mark_text_in_range(None, "ni", None, window, cx);
            assert!(field.marked.is_some());
        });
        assert!(events.borrow().is_empty());

        // Moving focus elsewhere without an OS `unmark_text` clears `marked` and commits.
        cx.update(|window, cx| window.focus(&other, cx));
        assert!(cx.refresh().is_ok());
        assert_eq!(*events.borrow(), vec![FieldEvent::Changed("ni".into())]);
        assert!(field.read_with(cx, |field, _| field.marked.is_none()));
        events.borrow_mut().clear();

        // Focusing back restores Up/Down/Enter/Escape.
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.enter(&Enter, window, cx);
            field.escape(&Escape, window, cx);
        });
        assert_eq!(
            *events.borrow(),
            vec![FieldEvent::Entered, FieldEvent::Escaped]
        );
    }

    #[gpui::test]
    fn blur_refocus_does_not_double_committed_ime_text(cx: &mut gpui::TestAppContext) {
        struct Host {
            field: gpui::Entity<Field>,
            other: FocusHandle,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(self.field.clone())
                    .child(div().track_focus(&self.other))
            }
        }

        let (host, cx) = cx.add_window_view(|_, cx| Host {
            field: cx.new(|cx| Field::new("Filter", cx)),
            other: cx.focus_handle(),
        });
        assert!(cx.refresh().is_ok());

        let (field, other) = host.read_with(cx, |h, _| (h.field.clone(), h.other.clone()));
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.replace_and_mark_text_in_range(None, "山田", None, window, cx);
            assert_eq!(field.committed_text().as_ref(), "");
        });

        // Clicking away blurs the field, commits locally, and discards the OS IME session.
        let _ = crate::platform::take_discard_marked_text_count();
        cx.update(|window, cx| window.focus(&other, cx));
        assert!(cx.refresh().is_ok());
        assert_eq!(crate::platform::take_discard_marked_text_count(), 1);
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "山田");
        assert_eq!(
            field.read_with(cx, |f, _| f.committed_text().clone()),
            "山田"
        );

        // Refocusing and receiving a stale commit of the same text followed by
        // the next composition must produce "山田朝", not "山田山田朝".
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.replace_text_in_range(None, "山田", window, cx);
            field.replace_and_mark_text_in_range(None, "あさ", None, window, cx);
            field.replace_text_in_range(None, "朝", window, cx);
        });
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "山田朝");

        // Deliberately composing the same text again after blur still appends it.
        cx.update(|window, cx| window.focus(&other, cx));
        assert!(cx.refresh().is_ok());
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.replace_and_mark_text_in_range(None, "あさ", None, window, cx);
            field.replace_text_in_range(None, "朝", window, cx);
        });
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "山田朝朝");

        // Moving the caret or selecting all after blur clears `finished_on_blur`
        // so real typing identical to the blurred preedit is never swallowed.
        field.update_in(cx, |field, window, cx| {
            field.clear(window, cx);
            field.replace_text_in_range(None, "x", window, cx);
            field.replace_and_mark_text_in_range(None, "a", None, window, cx);
        });
        cx.update(|window, cx| window.focus(&other, cx));
        assert!(cx.refresh().is_ok());
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.home(&Home, window, cx);
            field.replace_text_in_range(None, "a", window, cx);
        });
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "axa");

        field.update_in(cx, |field, window, cx| {
            field.clear(window, cx);
            field.replace_text_in_range(None, "x", window, cx);
            field.replace_and_mark_text_in_range(None, "a", None, window, cx);
        });
        cx.update(|window, cx| window.focus(&other, cx));
        assert!(cx.refresh().is_ok());
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.select_all(&SelectAll, window, cx);
            field.replace_text_in_range(None, "a", window, cx);
        });
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "a");
    }

    #[gpui::test]
    fn local_edit_while_marked_replaces_selection_and_discards_ime(cx: &mut gpui::TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| Field::new("Search", cx));
        assert!(cx.refresh().is_ok());

        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            field.replace_text_in_range(None, "x", window, cx);
            field.replace_and_mark_text_in_range(None, "a", None, window, cx);
            field.select_all(&SelectAll, window, cx);
            let _ = crate::platform::take_discard_marked_text_count();
            field.cut(&Cut, window, cx);
        });
        assert_eq!(crate::platform::take_discard_marked_text_count(), 1);
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "");
        assert_eq!(field.read_with(cx, |f, _| f.marked.clone()), None);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("xa".into())
        );
    }

    #[gpui::test]
    fn ime_bounds_for_range_shapes_unpainted_marked_text(cx: &mut gpui::TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| Field::new("Search", cx));
        assert!(cx.refresh().is_ok());

        field.update_in(cx, |field, window, cx| {
            let Some(bounds) = field.last_bounds else {
                unreachable!("field painted on initial refresh");
            };
            // Empty field still returns an in-bounds caret rect rather than None.
            let empty = field.bounds_for_range(0..0, bounds, window, cx);
            assert!(empty.is_some_and(|rect| rect.origin == bounds.origin));

            // Simulate Pinyin calling setMarkedText and immediately querying
            // firstRectForCharacterRange before the next frame paints.
            field.replace_and_mark_text_in_range(None, "song", None, window, cx);
            let rect = field.bounds_for_range(0..4, bounds, window, cx);
            let Some(rect) = rect else {
                unreachable!("unpainted marked text must still report bounds");
            };
            assert!(rect.left() >= bounds.left());
            assert!(rect.size.width > px(0.));
            assert_eq!(rect.top(), bounds.top());
            assert_eq!(rect.bottom(), bounds.bottom());
        });
    }

    #[gpui::test]
    fn korean_syllable_composition_emits_changed_only_on_commit(cx: &mut gpui::TestAppContext) {
        let events: Rc<RefCell<Vec<FieldEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        let (field, cx) = cx.add_window_view(|_, cx| {
            let field = Field::new("Search", cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_, _, event: &FieldEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
            field
        });

        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus, cx);
            // Composing jamo into one Hangul syllable: ㄷ -> 다 -> 달.
            field.replace_and_mark_text_in_range(None, "ㄷ", Some(1..1), window, cx);
            field.replace_and_mark_text_in_range(None, "다", Some(1..1), window, cx);
            field.replace_and_mark_text_in_range(None, "달", Some(1..1), window, cx);
            assert_eq!(field.text().as_ref(), "달");
            assert_eq!(field.committed_text().as_ref(), "");
        });
        assert!(events.borrow().is_empty());

        // Next syllable starts: OS commits "달" and marks "ㅂ" -> "비" -> "빛".
        field.update_in(cx, |field, window, cx| {
            field.replace_text_in_range(None, "달", window, cx);
            field.replace_and_mark_text_in_range(None, "ㅂ", Some(1..1), window, cx);
            field.replace_and_mark_text_in_range(None, "비", Some(1..1), window, cx);
            field.replace_and_mark_text_in_range(None, "빛", Some(1..1), window, cx);
            assert_eq!(field.text().as_ref(), "달빛");
            assert_eq!(field.committed_text().as_ref(), "달");
        });
        assert_eq!(*events.borrow(), vec![FieldEvent::Changed("달".into())]);
        events.borrow_mut().clear();

        field.update_in(cx, |field, window, cx| {
            field.replace_text_in_range(None, "빛", window, cx);
        });
        assert_eq!(*events.borrow(), vec![FieldEvent::Changed("달빛".into())]);
    }
}
