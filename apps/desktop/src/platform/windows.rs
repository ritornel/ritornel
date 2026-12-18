//! Windows: its window chrome and feel, and the few things done through
//! Win32 directly: the server the app starts, the process's memory as Task
//! Manager counts it, and a picture of the window for checking by eye. Its
//! menus, the app's and the context menus, are the ones the app draws
//! (`drawn.rs`), as its keys are the fallback's.
//!
//! Closing the window ends the app here, as it does on Linux, and must not
//! stop what is playing. So the server is not held by a pipe, as the
//! launcher's is (`ritornel_client::launch`): it is started apart from the
//! app, with a console of its own that no one sees, out of the app's job
//! where the job allows it, and with nothing of the app's open in it, and
//! outlives it however it ends. It carries a mark, by which a later run of
//! the app knows it started it: Quit stops a server with the mark, and
//! leaves any other running.

// Win32 is reached through `unsafe`, each block saying why it is sound.
#![allow(unsafe_code)]

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use ::windows::Foundation::TypedEventHandler;
use ::windows::UI::ViewManagement::{UIColorType, UISettings};
use ::windows::core::IInspectable;
use ritornel_client::launch::Program;
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CreateEventW, GetCurrentProcess, OpenEventW,
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, SYNCHRONIZATION_SYNCHRONIZE,
    TerminateProcess, WaitForSingleObject,
};

use super::{Chrome, Feel};

pub(crate) use super::fallback::{
    FITTING_SHOWS, KEYS, THIS_COMPUTER, UI_FONT, bring_forward_quietly, choose_folder, fit_window,
    forget_main_window, give_back, hold_appearance, key_text, main_window, pop_up_menu,
    scroll_details, start, swiped,
};

#[cfg(feature = "dev-tools")]
pub(crate) use super::fallback::dismiss_menu;

/// Windows' monospaced face.
pub(crate) const MONO_FONT: &str = "Consolas";

pub(crate) use ritornel_windows::locale::user_locale as locale;

pub(crate) fn reduce_motion() -> bool {
    super::cached_motion(|| {
        UISettings::new().and_then(|settings| settings.AnimationsEnabled()) == Ok(false)
    })
}

/// The bar is the caption, by the system's hit test, and the app draws the
/// window's buttons at its right for the system to treat as its own.
pub(crate) const CHROME: Chrome = Chrome {
    system_buttons: None,
    app_buttons: true,
    app_moves_window: false,
    padding: (12., 0.),
    menu_bar: false,
};

/// The accent chosen in Settings › Personalization › Colors, as Windows'
/// own apps read it, read now and again whenever the system's colours
/// change. Windows tells of a change on a thread of its own.
pub(crate) fn accents(_cx: &gpui::App) -> super::Accents {
    let (sender, readings) = futures::channel::mpsc::unbounded();
    let sender = std::sync::Arc::new(std::sync::Mutex::new(sender));
    let Ok(settings) = UISettings::new() else {
        return super::Accents::new(readings, ());
    };
    let changing = std::sync::Arc::clone(&sender);
    let changed = TypedEventHandler::<UISettings, IInspectable>::new(move |settings, _| {
        report(&changing, settings.ok().ok());
        Ok(())
    });
    // Read once watched, so no change is missed between the two.
    let token = settings.ColorValuesChanged(&changed).ok();
    report(&sender, Some(&settings));
    super::Accents::new(readings, token.map(|token| ColorWatch { settings, token }))
}

/// Sends the accent `settings` name. Each reading is sent before another is
/// made, so a change's reading never arrives before an older one.
fn report(
    sender: &std::sync::Mutex<futures::channel::mpsc::UnboundedSender<Option<gpui::Rgba>>>,
    settings: Option<&UISettings>,
) {
    if let Ok(sender) = sender.lock() {
        let _ = sender.unbounded_send(settings.and_then(accent));
    }
}

/// The system's colours, watched for a change until let go.
struct ColorWatch {
    settings: UISettings,
    token: i64,
}

impl Drop for ColorWatch {
    fn drop(&mut self) {
        let _ = self.settings.RemoveColorValuesChanged(self.token);
    }
}

/// The accent the system names, in sRGB.
fn accent(settings: &UISettings) -> Option<gpui::Rgba> {
    let color = settings.GetColorValue(UIColorType::Accent).ok()?;
    let channel = |value: u8| f32::from(value) / 255.;
    Some(gpui::Rgba {
        r: channel(color.R),
        g: channel(color.G),
        b: channel(color.B),
        a: 1.,
    })
}

/// Windows' pages stop at their ends.
pub(crate) const FEEL: Feel = Feel { rubber_band: false };

/// The server outlives the app.
pub(crate) const SERVER_APART: bool = true;

/// What a button that shows a folder in File Explorer says.
pub(crate) const SHOW_FOLDER: &str = "Show in File Explorer";

/// The accent Windows' controls wear where it can name none (`accents`):
/// its default blue.
pub(crate) const CONTROL_ACCENT: u32 = 0x0078d4ff;

/// The mark in a server's environment that says the app started it, as on
/// Linux. Windows offers no way to read another process's environment, so
/// the mark that is read is a named event the server holds (`mark_name`),
/// which lasts exactly as long as the server does.
const MARK: (&str, &str) = ("RITORNEL_STARTED_BY_APP", "1");

/// The name of the event that marks the server `pid` as the app's, in the
/// session's namespace.
fn mark_name(pid: u32) -> Vec<u16> {
    format!("Local\\ritornel-started-by-app-{pid}")
        .encode_utf16()
        .chain([0])
        .collect()
}

/// Starts `program` serving `data_dir`, apart from the app: with a console
/// of its own that no one sees, so that nothing done to the app's console
/// reaches it; out of the app's job where the job allows it, so that a job
/// that ends its processes with the app's launcher leaves it; and with its
/// standard streams on nothing, so that no closed pipe ends it. It is found
/// once it is up.
pub(crate) fn start_server(program: &Program, data_dir: &Path) -> std::io::Result<Child> {
    let spawn = |flags| {
        Command::new(&program.path)
            .creation_flags(flags)
            .arg("serve")
            .arg("--data-dir")
            .arg(data_dir)
            .args(&program.args)
            .envs(program.env.iter().map(|(name, value)| (name, value)))
            .env(MARK.0, MARK.1)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };
    let child =
        spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(CREATE_NO_WINDOW))?;
    let name = mark_name(child.id());
    // SAFETY: a name that ends in a nul, the live handle of the child just
    // spawned, and the event's own handle, closed here once the child holds
    // a copy of it, which it keeps until it ends.
    unsafe {
        let event = CreateEventW(std::ptr::null(), 1, 0, name.as_ptr());
        if !event.is_null() {
            let mut held: HANDLE = std::ptr::null_mut();
            DuplicateHandle(
                GetCurrentProcess(),
                event,
                child.as_raw_handle() as HANDLE,
                &mut held,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            );
            CloseHandle(event);
        }
    }
    Ok(child)
}

/// Whether the process `pid` is a server the app started: whether the
/// event that marks it is there, which only that server holds.
pub(crate) fn started_here(pid: u32) -> bool {
    let name = mark_name(pid);
    // SAFETY: a name that ends in a nul; the handle is closed at once.
    unsafe {
        let event = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
        if event.is_null() {
            return false;
        }
        CloseHandle(event);
    }
    true
}

/// Asks the server `pid` to stop, as the system asks a program to end
/// (`taskkill` without `/F` closes its windows, and the server's hidden one
/// stops it), waits up to `wait` for it to end, and kills it if it has not.
/// What it keeps is durable, so a kill loses only what a crash would.
pub(crate) fn stop_server(pid: u32, wait: Duration) {
    // SAFETY: a plain pid; the handle is checked here and closed below.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
    if process.is_null() {
        return;
    }
    let _ = Command::new("taskkill")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let wait = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: the process handle opened above, with the rights these need.
    unsafe {
        if WaitForSingleObject(process, wait) != WAIT_OBJECT_0 {
            TerminateProcess(process, 1);
        }
        CloseHandle(process);
    }
}

pub(crate) fn settings_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from)
}

/// The working set, in bytes.
pub(crate) fn footprint() -> Option<u64> {
    memory().map(|(working_set, _)| working_set)
}

pub(crate) fn memory_line() -> String {
    let mb = |bytes: u64| bytes as f64 / 1024. / 1024.;
    match memory() {
        Some((working_set, private)) => format!(
            "working set {:.0} MB, private bytes {:.0} MB",
            mb(working_set),
            mb(private)
        ),
        None => "unknown".to_owned(),
    }
}

/// The working set and the private bytes, in bytes.
fn memory() -> Option<(u64, u64)> {
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    counters.cb = size;
    // SAFETY: the buffer is a PROCESS_MEMORY_COUNTERS_EX of the size given.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    (ok != 0).then_some((counters.WorkingSetSize as u64, counters.PrivateUsage as u64))
}

#[cfg(feature = "dev-tools")]
pub(crate) use capture::screenshot;

#[cfg(feature = "dev-tools")]
mod capture {
    use std::path::Path;
    use std::ptr::null_mut;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, ClientToScreen,
        CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
        GetDIBits, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::{PW_CLIENTONLY, PrintWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, IsIconic, PW_RENDERFULLCONTENT,
    };

    const HGDI_ERROR: HGDIOBJ = (-1isize) as HGDIOBJ;

    /// Owns GDI capture handles and releases them in reverse dependency order on drop.
    struct Capture {
        screen: HDC,
        memory: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
    }

    impl Capture {
        fn new(w: i32, h: i32) -> Result<Self, String> {
            // SAFETY: null requests the screen DC; non-null check guards `ReleaseDC`.
            let screen = unsafe { GetDC(null_mut()) };
            if screen.is_null() {
                return Err(format!("GetDC failed: {}", std::io::Error::last_os_error()));
            }
            let mut gdi = Self {
                screen,
                memory: null_mut(),
                bitmap: null_mut(),
                previous: null_mut(),
            };
            // SAFETY: `screen` is live; `Drop` releases `screen` on any early return.
            gdi.memory = unsafe { CreateCompatibleDC(gdi.screen) };
            if gdi.memory.is_null() {
                return Err(format!(
                    "CreateCompatibleDC failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: `screen` is live and `w > 0 && h > 0`.
            gdi.bitmap = unsafe { CreateCompatibleBitmap(gdi.screen, w, h) };
            if gdi.bitmap.is_null() {
                return Err(format!(
                    "CreateCompatibleBitmap failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: both handles are live; `deselect` / `Drop` restores `previous`.
            let previous = unsafe { SelectObject(gdi.memory, gdi.bitmap) };
            if previous.is_null() || previous == HGDI_ERROR {
                return Err(format!(
                    "SelectObject failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            gdi.previous = previous;
            Ok(gdi)
        }

        /// Deselects `bitmap` from `memory` before `GetDIBits`, as Win32 requires.
        fn deselect(&mut self) {
            if !self.previous.is_null() {
                // SAFETY: `memory` is live and `previous` came from `SelectObject`.
                unsafe { SelectObject(self.memory, self.previous) };
                self.previous = null_mut();
            }
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.deselect();
            // SAFETY: each non-null handle was created by `Capture::new` and is freed once.
            unsafe {
                if !self.bitmap.is_null() {
                    DeleteObject(self.bitmap);
                }
                if !self.memory.is_null() {
                    DeleteDC(self.memory);
                }
                ReleaseDC(null_mut(), self.screen);
            }
        }
    }

    /// Captures the window client area through Win32 GDI and writes a PNG to `path`.
    pub(crate) fn screenshot(window: gpui::AnyWindowHandle, path: &Path, cx: &mut gpui::AsyncApp) {
        if let Err(error) = capture_png(window, path, cx) {
            crate::logs::event(
                "warn",
                "window screenshot failed",
                serde_json::json!({
                    "path": path.display().to_string(),
                    "error": error,
                }),
            );
        }
    }

    fn capture_png(
        window: gpui::AnyWindowHandle,
        path: &Path,
        cx: &mut gpui::AsyncApp,
    ) -> Result<(), String> {
        // Extract the HWND inside `window.update` and release GPUI's App/Window
        // borrow before calling `PrintWindow`, which can dispatch synchronous
        // messages back to the window procedure on the UI thread.
        let hwnd = window
            .update(cx, |_, window, _| {
                match HasWindowHandle::window_handle(window).ok()?.as_raw() {
                    RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                    _ => None,
                }
            })
            .map_err(|err| format!("window update failed: {err}"))?
            .ok_or_else(|| "window has no Win32 handle".to_owned())? as HWND;
        capture_hwnd(hwnd, path)
    }

    fn capture_hwnd(hwnd: HWND, path: &Path) -> Result<(), String> {
        if hwnd.is_null() {
            return Err("window handle is null".to_owned());
        }
        // SAFETY: `hwnd` is a non-null HWND.
        if unsafe { IsIconic(hwnd) } != 0 {
            return Err("window is minimized".to_owned());
        }
        let mut rect = RECT::default();
        // SAFETY: `hwnd` is live and `rect` is writable.
        if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
            return Err(format!(
                "GetClientRect failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let (w, h, width, height, byte_len) = capture_dimensions(rect).ok_or_else(|| {
            format!(
                "empty or invalid client rect ({}, {})..({}, {})",
                rect.left, rect.top, rect.right, rect.bottom
            )
        })?;
        let mut gdi = Capture::new(w, h)?;
        // SAFETY: `hwnd` is live and `gdi.memory` has the `w x h` bitmap selected.
        // Prefer `PrintWindow` with `PW_CLIENTONLY | PW_RENDERFULLCONTENT` for
        // D3D/DirectComposition content without Windows 11's invisible resize
        // borders; fall back to screen `BitBlt` from the client origin.
        let rop = SRCCOPY | CAPTUREBLT;
        let flags = PW_CLIENTONLY | PW_RENDERFULLCONTENT;
        let captured = unsafe { PrintWindow(hwnd, gdi.memory, flags) != 0 } || {
            let mut origin = POINT {
                x: rect.left,
                y: rect.top,
            };
            // SAFETY: `hwnd` is live, `origin` is writable, and `gdi.memory`
            // has the `w x h` bitmap selected.
            unsafe {
                ClientToScreen(hwnd, &mut origin) != 0
                    && BitBlt(gdi.memory, 0, 0, w, h, gdi.screen, origin.x, origin.y, rop) != 0
            }
        };
        if !captured {
            return Err(format!(
                "PrintWindow and BitBlt failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        gdi.deselect();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // Negative height requests a top-down 32-bit DIB in PNG row order.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        let mut pixels = vec![0u8; byte_len];
        let ptr = pixels.as_mut_ptr().cast();
        // SAFETY: `gdi.bitmap` is deselected, `pixels` holds `width * height * 4` bytes,
        // and `info.bmiHeader.biSize` is set.
        if unsafe {
            GetDIBits(
                gdi.memory,
                gdi.bitmap,
                0,
                height,
                ptr,
                &mut info,
                DIB_RGB_COLORS,
            )
        } == 0
        {
            return Err(format!(
                "GetDIBits failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        bgra_to_opaque_rgba(&mut pixels);
        let image = image::RgbaImage::from_raw(width, height, pixels)
            .ok_or_else(|| format!("pixel buffer did not match {width}x{height} RGBA"))?;
        image
            .save_with_format(path, image::ImageFormat::Png)
            .map_err(|err| format!("failed to write PNG: {err}"))?;
        Ok(())
    }

    fn capture_dimensions(rect: RECT) -> Option<(i32, i32, u32, u32, usize)> {
        let (w, h) = (
            rect.right.checked_sub(rect.left)?,
            rect.bottom.checked_sub(rect.top)?,
        );
        let (width, height) = (u32::try_from(w).ok()?, u32::try_from(h).ok()?);
        if width == 0 || height == 0 {
            return None;
        }
        let byte_len = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?
            .checked_mul(4)?;
        Some((w, h, width, height, byte_len))
    }

    fn bgra_to_opaque_rgba(pixels: &mut [u8]) {
        for [b, _, r, a] in pixels.as_chunks_mut::<4>().0 {
            std::mem::swap(b, r);
            *a = 255;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn capture_dimensions_rejects_empty_and_inverted_rects() {
            assert_eq!(
                capture_dimensions(RECT {
                    left: 10,
                    top: 20,
                    right: 110,
                    bottom: 70,
                }),
                Some((100, 50, 100, 50, 20_000))
            );
            assert_eq!(
                capture_dimensions(RECT {
                    left: 10,
                    top: 20,
                    right: 10,
                    bottom: 70,
                }),
                None
            );
            assert_eq!(
                capture_dimensions(RECT {
                    left: 50,
                    top: 20,
                    right: 10,
                    bottom: 70,
                }),
                None
            );
        }

        #[test]
        fn bgra_to_opaque_rgba_swaps_red_and_blue_and_sets_opaque_alpha() {
            let mut pixels = [0x11, 0x22, 0x33, 0x00, 0xaa, 0xbb, 0xcc, 0x40];
            bgra_to_opaque_rgba(&mut pixels);
            assert_eq!(pixels, [0x33, 0x22, 0x11, 0xff, 0xcc, 0xbb, 0xaa, 0xff]);
        }

        struct TestWindow(HWND);

        impl TestWindow {
            fn new(client_w: i32, client_h: i32, extra_style: u32) -> Self {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    AdjustWindowRectEx, CreateWindowExW, WS_OVERLAPPEDWINDOW,
                };
                let style = WS_OVERLAPPEDWINDOW | extra_style;
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: client_w,
                    bottom: client_h,
                };
                // SAFETY: writable RECT for style adjustment; window is never shown.
                assert_ne!(unsafe { AdjustWindowRectEx(&mut rect, style, 0, 0) }, 0);
                let class: [u16; 7] = [
                    b'S' as u16,
                    b'T' as u16,
                    b'A' as u16,
                    b'T' as u16,
                    b'I' as u16,
                    b'C' as u16,
                    0,
                ];
                let title: [u16; 1] = [0];
                // SAFETY: NUL-terminated UTF-16 class/title; invisible off-screen test window.
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        title.as_ptr(),
                        style,
                        0,
                        0,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        null_mut(),
                    )
                };
                assert!(!hwnd.is_null(), "CreateWindowExW failed");
                Self(hwnd)
            }
        }

        impl Drop for TestWindow {
            fn drop(&mut self) {
                use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;
                // SAFETY: `self.0` was created by `TestWindow::new` on this thread.
                unsafe { DestroyWindow(self.0) };
            }
        }

        #[test]
        fn capture_hwnd_crops_to_client_area_without_window_borders()
        -> Result<(), Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("client.png");
            let window = TestWindow::new(200, 120, 0);
            capture_hwnd(window.0, &path)?;
            let dims = image::image_dimensions(&path)?;
            assert_eq!(dims, (200, 120));
            Ok(())
        }

        #[test]
        fn capture_hwnd_rejects_minimized_window() -> Result<(), Box<dyn std::error::Error>> {
            use windows_sys::Win32::UI::WindowsAndMessaging::WS_MINIMIZE;
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("minimized.png");
            let window = TestWindow::new(200, 120, WS_MINIMIZE);
            let result = capture_hwnd(window.0, &path);
            assert!(
                matches!(&result, Err(error) if error.contains("minimized")),
                "expected minimized error, got {result:?}"
            );
            assert!(!path.exists(), "minimized capture must not write a PNG");
            Ok(())
        }

        #[test]
        fn capture_hwnd_reports_png_write_failure() -> Result<(), Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            let missing = dir.path().join("no-such-dir").join("shot.png");
            let window = TestWindow::new(200, 120, 0);
            let result = capture_hwnd(window.0, &missing);
            assert!(
                matches!(&result, Err(error) if error.contains("PNG")),
                "expected PNG write error, got {result:?}"
            );
            Ok(())
        }

        #[test]
        fn capture_hwnd_rejects_null_handle() -> Result<(), Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("null.png");
            let result = capture_hwnd(null_mut(), &path);
            assert!(
                matches!(&result, Err(error) if error.contains("null")),
                "expected null handle error, got {result:?}"
            );
            assert!(!path.exists());
            Ok(())
        }
    }
}

/// Log files inherit access from the data directory.
pub(crate) fn create_log_dir(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

pub(crate) fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
}
