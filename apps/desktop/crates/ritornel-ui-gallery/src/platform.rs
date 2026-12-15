//! GPUI provides an offscreen renderer on macOS and Linux. DirectX needs a window.
use std::time::Duration;

use gpui::{Result, px, size};

use super::{HEIGHT, Icons, WIDTH, capture::*, open};

#[cfg(not(windows))]
pub(super) fn capture(script: &str) -> Result<()> {
    let mut app = gpui::HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        std::sync::Arc::new(Icons),
        gpui_platform::current_headless_renderer,
    );
    let handle = app.open_window(size(px(WIDTH), px(HEIGHT)), open)?.into();
    for (verb, arg, held) in steps(script) {
        if verb == "wait" {
            app.advance_clock(Duration::from_millis(arg.parse()?));
        }
        app.run_until_parked();
        app.update_window(handle, |_, window, cx| step(verb, arg, held, window, cx))??;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn capture(script: &str) -> Result<()> {
    use gpui::{Bounds, WindowBounds, WindowOptions};
    let script = script.to_owned();
    gpui_platform::application()
        .with_assets(Icons)
        .run(move |cx| {
            let options = WindowOptions {
                show: false,
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(WIDTH), px(HEIGHT)),
                    cx,
                ))),
                ..Default::default()
            };
            let handle = match cx.open_window(options, open) {
                Ok(handle) => handle,
                Err(error) => super::fail(error),
            };
            cx.spawn(async move |cx| {
                for (verb, arg, held) in steps(&script) {
                    if verb == "wait" {
                        let ms = arg.parse().unwrap_or_else(|error| super::fail(error));
                        cx.background_executor()
                            .timer(Duration::from_millis(ms))
                            .await;
                    }
                    handle
                        .update(cx, |_, window, cx| step(verb, arg, held, window, cx))
                        .and_then(|result| result)
                        .unwrap_or_else(|error| super::fail(error));
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    Ok(())
}
