//! AppKit helpers for the Settings window: fitting its height to the
//! section shown while keeping its top in place, presenting the system's
//! folder picker as a sheet on it, reading the user's locale, and opening an
//! appearance held for a developer's pictures.
//!
//! Each is run from the run loop rather than inside GPUI's call: a frame
//! animated turns the run loop, and a sheet makes the window resign key,
//! and either would call into GPUI while it is borrowed.

// AppKit is reached through `unsafe`, each block saying why it is sound.
#![allow(unsafe_code)]

use std::cell::Cell;
use std::path::PathBuf;

use block2::RcBlock;
use futures::channel::oneshot;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSModalResponseOK, NSOpenPanel, NSView, NSViewLayerContentsPlacement, NSWindow,
};
use objc2_foundation::{NSLocale, NSPoint, NSRect, NSRunLoop, NSSize, NSString};

/// Runs `work` from the main run loop, when nothing of GPUI's is borrowed.
fn soon(work: impl Fn() + 'static) {
    let block = RcBlock::new(work);
    // SAFETY: the run loop copies the block and runs it once on the main thread.
    unsafe { NSRunLoop::mainRunLoop().performBlock(&block) };
}

/// Whether work queued for the window may still touch it: not once the app
/// is quitting, and not once GPUI has closed it, which lets go of its delegate.
fn alive(window: &NSWindow) -> bool {
    !super::mac::quitting() && window.delegate().is_some()
}

thread_local! {
    /// Whether a fit is moving a window now.
    static FITTING: Cell<bool> = const { Cell::new(false) };
    /// The height asked for meanwhile, which the fit moves on to.
    static NEXT: Cell<Option<f64>> = const { Cell::new(None) };
}

/// Makes the window's content `height` points tall, keeping its top where
/// it is, as AppKit moves between a settings window's sections: animated
/// once the window is on screen, at once before. A window not yet shown is
/// shown then, taking the keyboard unless `quietly`.
pub(super) fn fit(window: Retained<NSWindow>, height: f64, quietly: bool) {
    soon(move || {
        if !alive(&window) {
            return;
        }
        // The animation turns the run loop, so a fit asked for while it
        // runs arrives inside it: it is kept for when it ends, rather
        // than undone by it.
        if FITTING.get() {
            NEXT.set(Some(height));
            return;
        }
        FITTING.set(true);
        // Quit can close the window while it animates: it stays closed.
        let shown = window.isVisible();
        let mut asked = Some(height);
        while let Some(height) = asked.filter(|_| alive(&window)) {
            resize(&window, height);
            asked = NEXT.take();
        }
        FITTING.set(false);
        if !shown && alive(&window) {
            if quietly {
                window.orderFrontRegardless();
            } else {
                window.makeKeyAndOrderFront(None);
            }
        }
    });
}

/// Keeps what the view has drawn at its top and its own size while the window
/// changes height. A frame drawn for the last height can be shown at the
/// next, and by default Core Animation stretches it to fit, which shakes the
/// text a point or two until the next is drawn.
pub(super) fn pin_top(view: &NSView) {
    view.setLayerContentsPlacement(NSViewLayerContentsPlacement::TopLeft);
}

/// Cancels any active AppKit IME composition on `view`'s `NSTextInputContext`
/// (dismissing its candidate window and clearing its marked-text session).
/// Queued on the main run loop so AppKit never re-enters GPUI while borrowed.
pub(super) fn discard_marked_text(view: Retained<NSView>) {
    soon(move || {
        let Some(window) = view.window() else {
            return;
        };
        if !alive(&window) {
            return;
        }
        if let Some(context) = view.inputContext() {
            context.discardMarkedText();
        }
    });
}

fn resize(window: &NSWindow, height: f64) {
    let frame = window.frame();
    let content = window.contentRectForFrameRect(frame);
    if (content.size.height - height).abs() < 0.5 {
        return;
    }
    let wanted = window.frameRectForContentRect(NSRect::new(
        content.origin,
        NSSize::new(content.size.width, height),
    ));
    // AppKit counts from the bottom: the top stays where it is.
    let top = frame.origin.y + frame.size.height;
    let to = NSRect::new(
        NSPoint::new(frame.origin.x, top - wanted.size.height),
        NSSize::new(frame.size.width, wanted.size.height),
    );
    window.setFrame_display_animate(to, true, window.isVisible());
}

/// Asks for a folder with the system's picker, as a sheet on `window`: its
/// path, or `None` if it was cancelled.
pub(super) async fn choose_folder(
    window: Retained<NSWindow>,
    prompt: String,
    message: String,
) -> Result<Option<PathBuf>, String> {
    let (send, chosen) = oneshot::channel();
    let send = Cell::new(Some(send));
    soon(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        // No sheet on a window going away: the choice is cancelled.
        if !alive(&window) {
            if let Some(send) = send.take() {
                let _ = send.send(None);
            }
            return;
        }
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setAllowsMultipleSelection(false);
        panel.setCanCreateDirectories(false);
        panel.setPrompt(Some(&NSString::from_str(&prompt)));
        panel.setMessage(Some(&NSString::from_str(&message)));
        let answered = panel.clone();
        let send = Cell::new(send.take());
        let handler = RcBlock::new(move |response| {
            let path = (response == NSModalResponseOK)
                .then(|| answered.URL())
                .flatten()
                .and_then(|url| url.path())
                .map(|path| PathBuf::from(path.to_string()));
            if let Some(send) = send.take() {
                let _ = send.send(path);
            }
        });
        panel.beginSheetModalForWindow_completionHandler(&window, &handler);
    });
    chosen.await.map_err(|err| err.to_string())
}

/// The language a page's `Intl` writes in: the first the system prefers.
pub(super) fn locale() -> Option<String> {
    NSLocale::preferredLanguages()
        .firstObject()
        .map(|language| language.to_string())
}

/// Dresses the window in a light or a dark appearance whatever the
/// system's, for a developer's pictures: its buttons and title then match
/// the palette held.
pub(super) fn hold_appearance(window: &NSWindow, dark: bool) {
    // SAFETY: AppKit's own names for its two appearances.
    let name = unsafe {
        if dark {
            NSAppearanceNameDarkAqua
        } else {
            NSAppearanceNameAqua
        }
    };
    let appearance = NSAppearance::appearanceNamed(name);
    window.setAppearance(appearance.as_deref());
}
