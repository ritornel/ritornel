//! The Mac: its window chrome and feel, and the few things done through
//! AppKit directly: GPUI's window, bringing it forward without taking focus
//! from whoever is at the machine, a picture of it for checking by eye, the
//! process's memory, the system's context menu (`mac_menu.rs`), the
//! Settings window's height and folder picker (`mac_window.rs`), and what a
//! touchpad's scroll says that GPUI does not pass on.

// AppKit and the kernel are reached through `unsafe`, each block saying why
// it is sound.
#![allow(unsafe_code)]

use std::path::PathBuf;

use gpui::{AnyWindowHandle, AsyncApp, Pixels, Point};
use objc2::rc::Retained;
use objc2_app_kit::{NSView, NSWindow};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::{Chrome, Feel, Keys, ScrollDetails, ScrollPhase, held};

// The app ends only when it is quit, and its server with it, held by the
// launcher's pipe.
pub(crate) use super::fallback::{SERVER_APART, UI_FONT, start_server, started_here, stop_server};

/// The Mac's monospaced face.
pub(crate) const MONO_FONT: &str = "Menlo";

/// The three window buttons at the bar's left, 14 points each and 9 apart,
/// are the system's; a press on the bar moves the window, as a title bar's does.
pub(crate) const CHROME: Chrome = Chrome {
    system_buttons: Some(60.),
    app_buttons: false,
    app_moves_window: true,
    padding: (20., 16.),
    menu_bar: true,
};

/// A Mac's keys: ⌘[ and ⌘← are Back, ⌥← and ⌥→ skip, and a field moves by
/// words with ⌥ and to the line's ends with ⌘, as a Mac's own fields do.
pub(crate) const KEYS: Keys = Keys {
    quit: &["cmd-q"],
    hide: &["cmd-h"],
    hide_others: &["alt-cmd-h"],
    minimize: &["cmd-m"],
    back: &["cmd-[", "cmd-left"],
    forward: &["cmd-]", "cmd-right"],
    skip: held(false, true),
    word_left: &["alt-left"],
    word_right: &["alt-right"],
    select_word_left: &["alt-shift-left"],
    select_word_right: &["alt-shift-right"],
    delete_word_left: &["alt-backspace"],
    delete_to_start: &["cmd-backspace"],
    line_start: &["cmd-left"],
    line_end: &["cmd-right"],
    select_line_start: &["cmd-shift-left"],
    select_line_end: &["cmd-shift-right"],
    character_palette: &["ctrl-cmd-space"],
};

/// A key as a Mac's menus show it, in Apple's modifier order (`⌃⌥⇧⌘`): `⇧⌘F`, `⌥⌘U`, `⌘F`.
pub(crate) fn key_text(keystroke: &gpui::KeybindingKeystroke) -> String {
    let mods = keystroke.modifiers();
    let mut out = String::new();
    if mods.control {
        out.push('⌃');
    }
    if mods.alt {
        out.push('⌥');
    }
    if mods.shift {
        out.push('⇧');
    }
    if mods.platform {
        out.push('⌘');
    }
    match keystroke.key() {
        "backspace" => out.push('⌫'),
        "delete" => out.push('⌦'),
        "enter" | "return" => out.push('↩'),
        "up" => out.push('↑'),
        "down" => out.push('↓'),
        "left" => out.push('←'),
        "right" => out.push('→'),
        "tab" => out.push('⇥'),
        "escape" => out.push('⎋'),
        "space" => out.push_str("Space"),
        key if key.len() == 1 => {
            if let Some(ch) = key.chars().next() {
                out.push(ch.to_ascii_uppercase());
            }
        }
        key => out.push_str(key),
    }
    out
}

/// A Mac's pages stretch at their ends under a touchpad.
pub(crate) const FEEL: Feel = Feel { rubber_band: true };

/// macOS exposes a Dock icon and right-click Dock menu.
pub(crate) const HAS_DOCK: bool = true;

/// Whether System Settings › Accessibility › Display › Reduce motion is on.
pub(crate) fn reduce_motion() -> bool {
    super::cached_motion(|| {
        objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    })
}

pub(crate) fn start(_cx: &mut gpui::App) {
    watch_scrolls();
}

thread_local! {
    /// The app's Quit flag, as `defer_native_quit` is given it.
    static QUITTING: std::cell::RefCell<std::rc::Rc<std::cell::Cell<bool>>> =
        std::cell::RefCell::default();
    /// Whether the app currently displays a custom album-cover Dock icon.
    static CUSTOM_DOCK_ICON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the app is quitting: AppKit work queued for a window
/// (`mac_window.rs`) must not bring it back.
pub(super) fn quitting() -> bool {
    QUITTING.with_borrow(|quitting| quitting.get())
}

/// The Dock and logout can ask AppKit to terminate directly, bypassing our
/// Quit action. AppKit waits for a reply while it continues to dispatch events,
/// and `close_windows` closes the windows as Quit does.
pub(crate) fn defer_native_quit(
    stop: &crate::link::ServerStop,
    quitting: std::rc::Rc<std::cell::Cell<bool>>,
    close_windows: impl Fn() + 'static,
) {
    use objc2::MainThreadMarker;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopCommonModes};

    QUITTING.set(quitting.clone());
    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(main);
    let Some(delegate) = app.delegate() else {
        return;
    };
    let stop = stop.clone();
    let replying = std::cell::Cell::new(false);
    let should_terminate = block2::RcBlock::new(move |_: &AnyObject, app: &NSApplication| {
        set_dock_icon(None);
        if stop.peek().is_some() {
            return NSApplicationTerminateReply::TerminateNow;
        }
        if replying.replace(true) {
            return NSApplicationTerminateReply::TerminateLater;
        }
        if !quitting.replace(true) {
            // Asked from a main-queue callback, as `cx.quit()` asks, AppKit
            // waits inside it and GPUI runs nothing more until the reply: put
            // the windows out of sight now, for GPUI to close when it can.
            for window in app.windows() {
                window.orderOut(None);
            }
            close_windows();
        }
        let stop = stop.clone();
        crate::net::rt().spawn(async move {
            stop.await;
            let reply = block2::RcBlock::new(|| {
                if let Some(main) = MainThreadMarker::new() {
                    NSApplication::sharedApplication(main).replyToApplicationShouldTerminate(true);
                }
            });
            // AppKit waits in its modal run loop, possibly inside a main-queue
            // callback. CoreFoundation's calls, unlike NSRunLoop's, may be made
            // from this thread: schedule the reply in the common modes, which
            // include the modal one, and wake the loop.
            let Some(run_loop) = CFRunLoop::main() else {
                return;
            };
            // SAFETY: the mode is CoreFoundation's constant, and the block
            // captures nothing and runs on the main thread.
            unsafe {
                run_loop.perform_block(kCFRunLoopCommonModes.map(|mode| &**mode), Some(&reply));
            }
            run_loop.wake_up();
        });
        NSApplicationTerminateReply::TerminateLater
    });
    let object: &AnyObject = (*delegate).as_ref();
    // SAFETY: GPUI 0.3.13 installs its own delegate before calling us. Add the
    // optional NSApplicationDelegate method to that class without replacing an
    // implementation. Its ABI is NSUInteger (self, _cmd, NSApplication *).
    // The runtime copies the block for the lifetime of the method. AppKit calls
    // it on the main thread, which also owns the shared Quit flag.
    let added = unsafe {
        let imp = objc2::ffi::imp_implementationWithBlock(
            block2::RcBlock::as_ptr(&should_terminate).cast(),
        );
        let added = objc2::ffi::class_addMethod(
            std::ptr::from_ref(object.class()).cast_mut(),
            objc2::sel!(applicationShouldTerminate:),
            imp,
            c"Q@:@".as_ptr(),
        );
        if !added.as_bool() {
            objc2::ffi::imp_removeBlock(imp);
        }
        added.as_bool()
    };
    if added {
        // Refresh AppKit's cached optional delegate methods.
        app.setDelegate(None);
        app.setDelegate(Some(&delegate));
    } else {
        crate::logs::event(
            "warn",
            "AppKit quit deferral could not be installed",
            serde_json::json!({ "selector": "applicationShouldTerminate:" }),
        );
    }
}

/// Replaces GPUI's `applicationDockMenu:` on `NSApplication`'s delegate so the
/// Dock menu is built fresh from live state on every right-click without
/// growing GPUI's `menu_actions` vector or hitting its `autoenablesItems` hook.
pub(crate) fn install_dock_menu(
    build: impl Fn() -> Vec<super::MenuItem> + 'static,
    on_choose: impl Fn(usize) + 'static,
) {
    use objc2::MainThreadMarker;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSApplication, NSMenu};

    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(main);
    let Some(delegate) = app.delegate() else {
        return;
    };
    let target = super::mac_menu::new_dock_target(on_choose, main);
    let dock_menu = block2::RcBlock::new(move |_: &AnyObject, _: &NSApplication| -> *mut NSMenu {
        if quitting() {
            return std::ptr::null_mut();
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return std::ptr::null_mut();
        };
        let items = build();
        super::mac_menu::dock_menu(&target, &items, mtm)
    });
    let object: &AnyObject = (*delegate).as_ref();
    // SAFETY: GPUI installs its own `NSApplicationDelegate` before calling us.
    // `applicationDockMenu:` has ABI `NSMenu * (self, _cmd, NSApplication *)`,
    // returning an unowned menu pointer kept alive on the main thread until the
    // next call. The runtime retains the block (and `target` inside it) for the
    // method's life; `class_replaceMethod` replaces GPUI's stub or adds the
    // method if absent.
    let replaced = unsafe {
        let imp =
            objc2::ffi::imp_implementationWithBlock(block2::RcBlock::as_ptr(&dock_menu).cast());
        objc2::ffi::class_replaceMethod(
            std::ptr::from_ref(object.class()).cast_mut(),
            objc2::sel!(applicationDockMenu:),
            imp,
            c"@@:@".as_ptr(),
        )
    };
    if replaced.is_none() {
        // Refresh AppKit's cached optional delegate methods if the method was newly added.
        app.setDelegate(None);
        app.setDelegate(Some(&delegate));
    }
}

/// Builds an sRGB `NSImage` backed by an AppKit-owned premultiplied RGBA
/// `NSBitmapImageRep` from `icon`. Pure AppKit image construction (does not
/// touch `NSApplication` or the Dock), so unit tests exercise the FFI path.
fn build_dock_ns_image(icon: &super::DockIconRgba) -> Option<Retained<objc2_app_kit::NSImage>> {
    use objc2::{AnyThread, msg_send};
    use objc2_app_kit::{
        NSBitmapFormat, NSBitmapImageRep, NSCalibratedRGBColorSpace, NSColorSpace, NSImage,
    };
    use objc2_foundation::NSSize;

    let (Ok(width), Ok(height)) = (isize::try_from(icon.width), isize::try_from(icon.height))
    else {
        return None;
    };
    let row_bytes = width.checked_mul(4)?;
    let expected = (row_bytes as usize).checked_mul(height as usize)?;
    if width <= 0 || height <= 0 || icon.rgba.len() != expected {
        return None;
    }
    // SAFETY: Passing null planes instructs AppKit to allocate and own the
    // pixel buffer for `width x height` premultiplied 8-bpc RGBA. The
    // arguments match AppKit's `NSBitmapImageRep` initializer ABI.
    let rep: Option<Retained<NSBitmapImageRep>> = unsafe {
        msg_send![
            NSBitmapImageRep::alloc(),
            initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>(),
            pixelsWide: width,
            pixelsHigh: height,
            bitsPerSample: 8isize,
            samplesPerPixel: 4isize,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: NSCalibratedRGBColorSpace,
            bitmapFormat: NSBitmapFormat::empty(),
            bytesPerRow: row_bytes,
            bitsPerPixel: 32isize,
        ]
    };
    let rep = rep?;
    let dst = rep.bitmapData();
    if dst.is_null() || rep.bytesPerRow() != row_bytes {
        return None;
    }
    // SAFETY: `rep` owns a writable buffer of `expected` bytes (`row_bytes * height`)
    // and `icon.rgba` has exact length `expected`.
    unsafe {
        std::ptr::copy_nonoverlapping(icon.rgba.as_ptr(), dst, expected);
    }
    // Retag from Generic RGB (gamma 1.8) to sRGB so covers match the player bar.
    let rep = rep
        .bitmapImageRepByRetaggingWithColorSpace(&NSColorSpace::sRGBColorSpace())
        .unwrap_or(rep);
    let image = NSImage::initWithSize(
        NSImage::alloc(),
        NSSize::new(f64::from(icon.width), f64::from(icon.height)),
    );
    image.addRepresentation(&rep);
    Some(image)
}

/// Sets the macOS Dock icon from premultiplied sRGB RGBA pixels, or restores
/// the bundle's default application icon when `icon` is `None`.
pub(crate) fn set_dock_icon(icon: Option<&super::DockIconRgba>) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;

    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(main);
    let Some(icon) = icon else {
        if CUSTOM_DOCK_ICON.replace(false) {
            // SAFETY: Passing `None` on the main thread restores the bundle's
            // default application icon.
            unsafe { app.setApplicationIconImage(None) };
        }
        return;
    };
    if quitting() {
        return;
    }
    let Some(image) = build_dock_ns_image(icon) else {
        return;
    };
    // SAFETY: `image` is a valid `NSImage` on the main thread.
    unsafe { app.setApplicationIconImage(Some(&image)) };
    CUSTOM_DOCK_ICON.set(true);
}

/// The accent chosen in System Settings › Appearance, read now and again
/// whenever AppKit says the system's colours have changed. Multicolor, the
/// first choice there, leaves each app its own accent, as Apple's guidance
/// asks: the system then writes no `AppleAccentColor`, and the app keeps its
/// own.
pub(crate) fn accents(_cx: &gpui::App) -> super::Accents {
    let (sender, readings) = futures::channel::mpsc::unbounded();
    let first = sender.clone();
    let changed = block2::RcBlock::new(
        move |_: std::ptr::NonNull<objc2_foundation::NSNotification>| {
            let _ = sender.unbounded_send(accent());
        },
    );
    let center = objc2_foundation::NSNotificationCenter::defaultCenter();
    // SAFETY: the name is AppKit's own constant, no object is named, and
    // the main queue runs the block on the main thread, where the accent
    // is read. The block owns what it holds, a sender that may go to any
    // thread.
    let observer = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(objc2_app_kit::NSSystemColorsDidChangeNotification),
            None,
            Some(&objc2_foundation::NSOperationQueue::mainQueue()),
            &changed,
        )
    };
    // Read once watched, so no change is missed between the two.
    let _ = first.unbounded_send(accent());
    super::Accents::new(readings, Observer(observer))
}

/// An observer of the notification centre's, removed when let go.
struct Observer(Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>);

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: the observer is the one the centre gave back for a block.
        unsafe {
            objc2_foundation::NSNotificationCenter::defaultCenter().removeObserver(self.0.as_ref());
        }
    }
}

/// The accent the system names, in sRGB, or `None` for Multicolor.
fn accent() -> Option<gpui::Rgba> {
    let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
    defaults.objectForKey(objc2_foundation::ns_string!("AppleAccentColor"))?;
    let color = objc2_app_kit::NSColor::controlAccentColor()
        .colorUsingColorSpace(&objc2_app_kit::NSColorSpace::sRGBColorSpace())?;
    Some(gpui::Rgba {
        r: color.redComponent() as f32,
        g: color.greenComponent() as f32,
        b: color.blueComponent() as f32,
        a: 1.,
    })
}

pub(crate) fn settings_dir() -> Option<PathBuf> {
    super::home().map(|home| home.join("Library/Application Support"))
}

/// The system's context menu, popped up over GPUI's view (`mac_menu.rs`).
pub(crate) async fn pop_up_menu(
    window: AnyWindowHandle,
    items: Vec<super::MenuItem>,
    under: Option<usize>,
    at: Point<Pixels>,
    min_width: f32,
    cx: &mut AsyncApp,
) -> Option<usize> {
    let view = window
        .update(cx, |_, window, _| view(window))
        .ok()
        .flatten()?;
    super::mac_menu::pop_up(
        view,
        items,
        under,
        f32::from(at.x),
        f32::from(at.y),
        min_width,
    )
    .await
}

#[cfg(feature = "dev-tools")]
pub(crate) fn dismiss_menu(_cx: &mut gpui::App) {
    super::mac_menu::dismiss();
}

/// A window opened hidden is shown once it is first fitted (`fit_window`),
/// so it never appears at a height it then leaves.
pub(crate) const FITTING_SHOWS: bool = true;

/// What a button that shows a folder in Finder says.
pub(crate) const SHOW_FOLDER: &str = "Show in Finder";

/// The accent AppKit's controls wear on Multicolor, where the system names
/// none (`accents`): its blue, as a switch that is on draws it.
pub(crate) const CONTROL_ACCENT: u32 = 0x027affff;

/// What the picker calls the computer the app runs on.
pub(crate) const THIS_COMPUTER: &str = "This Mac";

/// Makes the window's content `height` points tall, keeping its top where
/// it is, and shows it if it is hidden (`mac_window.rs`).
pub(crate) fn fit_window(window: &mut gpui::Window, height: f32, quietly: bool) {
    if let Some(view) = view(window) {
        super::mac_window::pin_top(&view);
    }
    if let Some(ns) = ns_window(window) {
        super::mac_window::fit(ns, f64::from(height), quietly);
    }
}

/// The system's folder picker, as a sheet on the window.
pub(crate) async fn choose_folder(
    window: AnyWindowHandle,
    prompt: String,
    message: String,
    cx: &mut AsyncApp,
) -> Result<Option<PathBuf>, String> {
    let ns = window
        .update(cx, |_, window, _| ns_window(window))
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "the window closed".to_owned())?;
    super::mac_window::choose_folder(ns, prompt, message).await
}

/// The language the system prefers, as a BCP 47 tag.
pub(crate) fn locale() -> Option<String> {
    super::mac_window::locale()
}

/// Dresses the window light or dark, whatever the system's appearance.
pub(crate) fn hold_appearance(window: &gpui::Window, dark: bool) {
    if let Some(ns) = ns_window(window) {
        super::mac_window::hold_appearance(&ns, dark);
    }
}

/// GPUI's own `NSView` for a window.
pub(crate) fn view(window: &gpui::Window) -> Option<Retained<NSView>> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: GPUI hands out its live content NSView, and windows are only
    // touched on the main thread.
    unsafe { Retained::retain(appkit.ns_view.as_ptr().cast::<NSView>()) }
}

pub(crate) fn ns_window(window: &gpui::Window) -> Option<Retained<NSWindow>> {
    view(window)?.window()
}

/// In front, without becoming the active app: GPUI stops drawing a window
/// that is covered.
/// An accessory app: no icon in the Dock, and the menu bar stays the
/// frontmost app's.
#[cfg(any(test, feature = "dev-tools"))]
pub(crate) fn keep_out_of_the_dock() {
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        objc2_app_kit::NSApplication::sharedApplication(mtm)
            .setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
    }
}

pub(crate) fn bring_forward_quietly(window: &gpui::Window) {
    if let Some(window) = ns_window(window) {
        window.orderFrontRegardless();
    }
}

/// Saves a picture of the window alone, without its shadow.
#[cfg(feature = "dev-tools")]
pub(crate) fn screenshot(window: AnyWindowHandle, path: &std::path::Path, cx: &mut AsyncApp) {
    let Ok(Some(number)) = window.update(cx, |_, window, _| {
        ns_window(window).map(|ns| ns.windowNumber())
    }) else {
        return;
    };
    let _ = std::process::Command::new("screencapture")
        .args(["-x", "-o", &format!("-l{number}")])
        .arg(path)
        .status();
}

/// The process's physical footprint, as Activity Monitor's Memory column
/// shows it, in bytes.
pub(crate) fn footprint() -> Option<u64> {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let pointer = (&raw mut info).cast::<libc::rusage_info_t>();
    // SAFETY: the buffer is a rusage_info_v2, the flavour asked for.
    let status =
        unsafe { libc::proc_pid_rusage(std::process::id() as i32, libc::RUSAGE_INFO_V2, pointer) };
    (status == 0).then_some(info.ri_phys_footprint)
}

/// Hands freed memory back to the system: macOS's allocator keeps the pages
/// of freed covers otherwise, and they count in the footprint.
pub(crate) fn give_back() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: a null zone means every zone; a goal of 0 means as much as can be.
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

thread_local! {
    /// Window number of the main window, so scroll/swipe events on Settings
    /// or modal sheets do not bleed into the main window's gesture state.
    static MAIN_WINDOW: std::cell::Cell<Option<isize>> = const { std::cell::Cell::new(None) };
    /// What AppKit said of the scroll it last delivered. GPUI's event
    /// leaves out its gesture and momentum phases as they are (GPUI folds a
    /// touch that lifts without scrolling into a move, and momentum into
    /// moves) and its unaccelerated delta, which WebKit stretches a page by.
    static LAST_SCROLL: std::cell::Cell<Option<ScrollDetails>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// The swipe across under way, and whether the scroll being handled now
    /// asks to navigate.
    static SWIPE: std::cell::RefCell<crate::swipe::Gesture> = std::cell::RefCell::default();
    static SWIPED: std::cell::Cell<Option<gpui::NavigationDirection>> =
        const { std::cell::Cell::new(None) };
}

fn reset_scroll_state() {
    LAST_SCROLL.with(|last| last.set(None));
    SWIPE.with(|swipe| *swipe.borrow_mut() = crate::swipe::Gesture::default());
    SWIPED.with(|swiped| swiped.set(None));
}

/// Registers the main window's AppKit window number and clears any prior
/// window's scroll/swipe state.
pub(crate) fn main_window(window: &gpui::Window) {
    let number = ns_window(window).map(|ns| ns.windowNumber());
    MAIN_WINDOW.with(|main| main.set(number));
    reset_scroll_state();
}

/// Clears main-window scroll/swipe state when the main window closes.
pub(crate) fn forget_main_window() {
    MAIN_WINDOW.with(|main| main.set(None));
    reset_scroll_state();
}

/// Whether the scroll being handled asks to navigate. The monitor sees every
/// window's scrolls, and the main window hears only its own, so the answer
/// holds for that one scroll: a swipe in Settings, or over something that
/// keeps its scroll, does not wait to navigate the main window on the next.
pub(crate) fn swiped() -> Option<gpui::NavigationDirection> {
    SWIPED.with(std::cell::Cell::take)
}

/// From `NSEventPhase`'s bits.
fn phase(bits: usize) -> ScrollPhase {
    match bits {
        1 => ScrollPhase::Began,
        2 | 4 => ScrollPhase::Changed,
        8 => ScrollPhase::Ended,
        16 => ScrollPhase::Cancelled,
        32 => ScrollPhase::MayBegin,
        _ => ScrollPhase::None,
    }
}

/// Reads every scroll as AppKit has it, before GPUI is given it. Once.
fn watch_scrolls() {
    use objc2::runtime::AnyObject;
    use objc2::{msg_send, sel};
    use objc2_app_kit::{NSEvent, NSEventMask};

    let block = block2::RcBlock::new(|event: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: AppKit hands the monitor a live event, on the main thread.
        let ns = unsafe { event.as_ref() };
        if let Some(main) = MAIN_WINDOW.with(std::cell::Cell::get)
            && ns.windowNumber() != main
        {
            return event.as_ptr();
        }
        let object: &AnyObject = ns;
        // SAFETY: `respondsToSelector:` is NSObject's; the private getter is
        // only called when the event answers to it, and returns a CGFloat.
        let answers: bool =
            unsafe { msg_send![object, respondsToSelector: sel!(_unacceleratedScrollingDeltaY)] };
        let unaccelerated: f64 = if answers {
            unsafe { msg_send![object, _unacceleratedScrollingDeltaY] }
        } else {
            ns.scrollingDeltaY()
        };
        LAST_SCROLL.with(|last| {
            last.set(Some(ScrollDetails {
                phase: phase(ns.phase().0),
                momentum: phase(ns.momentumPhase().0),
                unaccelerated_dy: -(unaccelerated as f32),
                timestamp: ns.timestamp(),
            }));
        });
        // A swipe across, for navigation (`swipe.rs`): with natural scrolling the
        // delta is the way the fingers went; without it, the other way.
        let gesture = if !ns.momentumPhase().is_empty() {
            crate::swipe::Phase::Other
        } else if ns.phase().contains(objc2_app_kit::NSEventPhase::Began) {
            crate::swipe::Phase::Began
        } else if ns.phase().contains(objc2_app_kit::NSEventPhase::Changed) {
            crate::swipe::Phase::Changed
        } else {
            crate::swipe::Phase::Other
        };
        let across = ns.scrollingDeltaX();
        let right = if ns.isDirectionInvertedFromDevice() {
            across
        } else {
            -across
        };
        let direction = SWIPE.with(|swipe| {
            swipe
                .borrow_mut()
                .scroll(gesture, right, ns.scrollingDeltaY())
        });
        SWIPED.with(|swiped| swiped.set(direction));
        event.as_ptr()
    });
    // SAFETY: the block returns the event it was given, a valid pointer.
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::ScrollWheel, &block)
    };
    // The monitor lives as long as the app.
    std::mem::forget(monitor);
}

/// The scroll AppKit last delivered: the one GPUI is handling now.
pub(crate) fn scroll_details() -> Option<ScrollDetails> {
    LAST_SCROLL.with(std::cell::Cell::get)
}

/// The footprint two ways: the kernel's `ri_phys_footprint`, which counts
/// graphics memory the system could reclaim, and the `footprint` tool's
/// total, which Activity Monitor's figure is closer to.
pub(crate) fn memory_line() -> String {
    let kernel = footprint().map_or(-1., |bytes| bytes as f64 / 1024. / 1024.);
    let tool = std::process::Command::new("footprint")
        .arg("-p")
        .arg(std::process::id().to_string())
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find(|line| line.contains("Footprint:"))
                .and_then(|line| line.split("Footprint:").nth(1))
                .map(|rest| rest.split('(').next().unwrap_or("").trim().to_owned())
        })
        .unwrap_or_default();
    format!("phys_footprint {kernel:.0} MB, footprint tool {tool}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_text_formats_modifiers_in_apple_order() {
        let format = |spec: &'static str| {
            let stroke = gpui::Keystroke::parse(spec)
                .unwrap_or_else(|e| unreachable!("valid keystroke {spec}: {e}"));
            key_text(&gpui::KeybindingKeystroke::from_keystroke(stroke))
        };
        assert_eq!(format("cmd-shift-f"), "⇧⌘F");
        assert_eq!(format("shift-cmd-f"), "⇧⌘F");
        assert_eq!(format("alt-cmd-u"), "⌥⌘U");
        assert_eq!(format("alt-left"), "⌥←");
        assert_eq!(format("alt-right"), "⌥→");
        assert_eq!(format("cmd-["), "⌘[");
        assert_eq!(format("cmd-f"), "⌘F");
        assert_eq!(format("ctrl-alt-shift-cmd-k"), "⌃⌥⇧⌘K");
    }

    #[test]
    fn build_dock_ns_image_creates_srgb_bitmap_rep_and_rejects_mismatched_buffer() {
        let bad = crate::platform::DockIconRgba {
            width: 4,
            height: 4,
            rgba: vec![0; 12],
        };
        assert!(build_dock_ns_image(&bad).is_none());

        let mut rgba = vec![0u8; 4 * 4 * 4];
        if let Some(first) = rgba.get_mut(0..4) {
            first.copy_from_slice(&[100, 150, 200, 255]);
        }
        let good = crate::platform::DockIconRgba {
            width: 4,
            height: 4,
            rgba,
        };
        let image =
            build_dock_ns_image(&good).unwrap_or_else(|| unreachable!("valid RGBA builds NSImage"));
        let size = image.size();
        assert_eq!((size.width, size.height), (4.0, 4.0));
        assert_eq!(image.representations().count(), 1);
    }
}
