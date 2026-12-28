//! What marks the app when it runs on a sandbox and not on a person's own
//! library: an amber line along the top of each window, an amber ground under
//! the title bar's connection, and the sandbox's name in the window titles.
//! Only a `dev-tools` build takes `--sandbox`, so a shipped app shows none.

use gpui::{App, Div, Global, IntoElement, ParentElement, SharedString, Styled, div, px};

use crate::theme::{self, Status};

/// The sandbox the app runs on, by what its window titles begin with.
pub(crate) struct Sandbox(String);

impl Global for Sandbox {}

/// A preview may open on a device without changing activation or input handling.
#[cfg(feature = "dev-tools")]
pub(crate) struct StartDevice(pub(crate) String);

#[cfg(feature = "dev-tools")]
impl Global for StartDevice {}

impl Sandbox {
    pub(crate) fn new(label: &str) -> Self {
        Self(if label.starts_with("Sandbox") {
            format!("[{label}] ")
        } else {
            format!("[Sandbox {label}] ")
        })
    }
}

/// A window's title, which says so on a sandbox.
pub(crate) fn title(name: &str, cx: &App) -> SharedString {
    let prefix = cx.try_global::<Sandbox>().map_or("", |sandbox| &sandbox.0);
    format!("{prefix}{name}").into()
}

/// The line along the top of a window, over what is there and moving nothing.
pub(crate) fn line(cx: &App) -> Option<impl IntoElement + use<>> {
    cx.has_global::<Sandbox>().then(|| {
        div()
            .absolute()
            .top_0()
            .left_0()
            .w_full()
            .h(px(3.))
            .bg(theme::need())
    })
}

/// The ground under the title bar's connection.
pub(crate) fn ground(connection: Div) -> Div {
    let (ground, _) = Status::Need.pill();
    div()
        .min_w_0()
        .px(px(8.))
        .py(px(3.))
        .rounded(px(theme::radius::SM))
        .bg(ground)
        .child(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn titles_name_the_sandbox_once(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert_eq!(title("Ritornel", cx), "Ritornel");
            assert!(line(cx).is_none());
            for (label, titled) in [
                ("tones", "[Sandbox tones] Ritornel"),
                ("Sandbox", "[Sandbox] Ritornel"),
                ("Sandbox 2", "[Sandbox 2] Ritornel"),
            ] {
                cx.set_global(Sandbox::new(label));
                assert_eq!(title("Ritornel", cx), titled);
                assert!(line(cx).is_some());
            }
        });
    }
}
