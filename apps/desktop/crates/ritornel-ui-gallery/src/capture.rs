//! Scripted input and PNGs. Coordinates are window-relative points.
use std::io::Error;

use gpui::{
    App, KeyDownEvent, KeyUpEvent, Keystroke, MouseDownEvent, MouseUpEvent, PlatformInput, Result,
    Window, point, px,
};

/// The flag records whether the left mouse button was held before this step.
pub(super) fn steps(script: &str) -> impl Iterator<Item = (&str, &str, bool)> {
    let mut held = false;
    script
        .split(';')
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .take_while(|step| *step != "quit")
        .map(move |step| {
            let (verb, arg) = step.split_once(' ').unwrap_or((step, ""));
            let was_held = held;
            match verb {
                "press" => held = true,
                "release" => held = false,
                _ => {}
            }
            (verb, arg, was_held)
        })
}

pub(super) fn step(
    verb: &str,
    arg: &str,
    held: bool,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    window.simulate_next_frame(cx);
    window.refresh();
    window.draw(cx).clear(cx);
    match verb {
        "shot" => window.render_to_image()?.save(arg)?,
        "wait" => (),
        "move" | "press" | "release" => {
            let position = if verb == "release" && arg.is_empty() {
                window.mouse_position()
            } else {
                let (x, y) = arg
                    .split_once(' ')
                    .ok_or_else(|| Error::other("expected x y"))?;
                point(px(x.parse()?), px(y.parse()?))
            };
            window.dispatch_event(
                PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position,
                    modifiers: gpui::Modifiers::none(),
                    pressed_button: held.then_some(gpui::MouseButton::Left),
                }),
                cx,
            );
            if verb == "press" {
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
            } else if verb == "release" {
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
            }
        }
        "key" => {
            let keystroke = Keystroke::parse_with_os(arg, cx.platform_info().os)?;
            window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        }
        _ => return Err(Error::other(format!("Unknown gallery step: {verb}")).into()),
    }
    Ok(())
}
