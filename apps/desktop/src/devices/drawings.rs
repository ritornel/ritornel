//! The devices' own small drawings, each a few flat shapes on a square of
//! 32 points, by the word path the contract names them with, such as
//! `player.ipod_video.black`. A key this client has no drawing for falls
//! back to the nearest it has: the words before the last, then the device's
//! default, then a plain player or folder ("Devices" in
//! docs/internals/desktop.md).

use gpui::{Div, ParentElement, SharedString, Styled, div, px, rgba};
use ritornel_contract::{SyncDeviceIcon, SyncDeviceKind, SyncDevicePurpose};

/// A shape, in points of the square.
#[derive(Debug, Clone, Copy)]
enum Shape {
    /// A rectangle: where it starts, how big it is, and its corners' radius.
    Rect(f32, f32, f32, f32, f32),
    /// A disc: its middle and its radius.
    Disc(f32, f32, f32),
    Path(&'static str),
}

/// A shape and its colour, as `0xrrggbb`: a drawing looks the same in both
/// appearances, as the thing it draws does.
type Layer = (Shape, u32);

/// The edge of what is drawn, which shows on a light ground and a dark one
/// where the body itself would be lost on one of them.
const EDGE: u32 = 0x82858c;

struct Drawing {
    key: &'static str,
    /// What its menu item says.
    name: &'static str,
    /// Drawn in order, the first at the back. The first is its outline.
    layers: &'static [Layer],
}

const DRAWINGS: &[Drawing] = &[
    Drawing {
        key: "player.ipod_video",
        name: "iPod, white",
        layers: &[
            (Shape::Rect(7., 1.5, 18., 29., 3.4), EDGE),
            (Shape::Rect(7.9, 2.4, 16.2, 27.2, 2.6), 0xf3f3f1),
            (Shape::Rect(9.6, 4.4, 12.8, 9.6, 0.9), 0x1c2632),
            (Shape::Disc(16., 21.8, 5.4), 0xd5d7dc),
            (Shape::Disc(16., 21.8, 1.9), 0xf3f3f1),
        ],
    },
    Drawing {
        key: "player.ipod_video.black",
        name: "iPod, black",
        layers: &[
            (Shape::Rect(7., 1.5, 18., 29., 3.4), EDGE),
            (Shape::Rect(7.9, 2.4, 16.2, 27.2, 2.6), 0x26272b),
            (Shape::Rect(9.6, 4.4, 12.8, 9.6, 0.9), 0xa9c4dd),
            (Shape::Disc(16., 21.8, 5.4), 0x4d5057),
            (Shape::Disc(16., 21.8, 1.9), 0x26272b),
        ],
    },
    Drawing {
        key: "player.other",
        name: "Player",
        layers: &[
            (Shape::Rect(8., 2.5, 16., 27., 3.4), EDGE),
            (Shape::Rect(8.9, 3.4, 14.2, 25.2, 2.6), 0xb9bdc6),
            (Shape::Rect(10.6, 5.2, 10.8, 13.4, 1.), 0x1f2a36),
            (Shape::Disc(12.6, 24., 1.5), 0x4d5057),
            (Shape::Disc(16., 24., 1.5), 0x4d5057),
            (Shape::Disc(19.4, 24., 1.5), 0x4d5057),
        ],
    },
    Drawing {
        key: "phone",
        name: "Phone",
        layers: &[
            (Shape::Rect(9., 1.5, 14., 29., 3.2), EDGE),
            (Shape::Rect(9.9, 2.4, 12.2, 27.2, 2.4), 0x25272c),
            (Shape::Rect(10.8, 4.6, 10.4, 21.4, 0.8), 0x7fa6cf),
            (Shape::Rect(14., 27.2, 4., 0.9, 0.45), 0x82858c),
        ],
    },
    Drawing {
        key: "car_stereo",
        name: "Car stereo",
        layers: &[
            (Shape::Rect(1.5, 8.5, 29., 15., 2.6), EDGE),
            (Shape::Rect(2.4, 9.4, 27.2, 13.2, 1.8), 0x2a2c31),
            (Shape::Rect(9.6, 11.6, 12.8, 5.6, 0.8), 0x8fc2e6),
            (Shape::Rect(9.6, 18.8, 12.8, 1.6, 0.8), 0x5b5f67),
            (Shape::Disc(6., 16., 2.3), 0x9a9ea7),
            (Shape::Disc(26., 16., 2.3), 0x9a9ea7),
        ],
    },
    Drawing {
        key: "usb_stick",
        name: "USB stick",
        layers: &[
            (Shape::Rect(11.5, 2., 9., 9.5, 0.8), EDGE),
            (Shape::Rect(12.4, 2.9, 7.2, 8., 0.3), 0xd9dbe0),
            (Shape::Rect(13.6, 5., 1.6, 2., 0.2), 0x4d5057),
            (Shape::Rect(16.8, 5., 1.6, 2., 0.2), 0x4d5057),
            (Shape::Rect(9., 10.5, 14., 19.5, 2.4), EDGE),
            (Shape::Rect(9.9, 11.4, 12.2, 17.7, 1.7), 0x3f5878),
        ],
    },
    Drawing {
        key: "sd_card",
        name: "Memory card",
        layers: &[
            (
                Shape::Path("M9 2h10.2L26 8.4V28a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2z"),
                EDGE,
            ),
            (
                Shape::Path(
                    "M9.2 2.9h9.6l6.3 5.9v18.8a1.5 1.5 0 0 1-1.5 1.5H9.4a1.5 1.5 0 0 1-1.5-1.5V4.4a1.5 1.5 0 0 1 1.3-1.5z",
                ),
                0x2a2c31,
            ),
            (Shape::Rect(10., 4.6, 1.6, 4.2, 0.4), 0xd8b65a),
            (Shape::Rect(13., 4.6, 1.6, 4.2, 0.4), 0xd8b65a),
            (Shape::Rect(16., 4.6, 1.6, 4.2, 0.4), 0xd8b65a),
            (Shape::Rect(10., 14., 13., 11., 1.), 0x5d8fd0),
        ],
    },
    Drawing {
        key: "folder",
        name: "Folder",
        layers: &[
            (
                Shape::Path(
                    "M2 8.2A2.2 2.2 0 0 1 4.2 6h7.3c.7 0 1.3.3 1.7.8L14.8 9H28a2 2 0 0 1 2 2v13.8A2.2 2.2 0 0 1 27.8 27H4.2A2.2 2.2 0 0 1 2 24.8z",
                ),
                0x3f86c9,
            ),
            (Shape::Rect(2., 11.2, 28., 15.8, 2.2), 0x5b9fdd),
        ],
    },
];

/// The drawings a device can be given, by key and by name.
pub(crate) fn choices() -> impl Iterator<Item = (&'static str, &'static str)> {
    DRAWINGS.iter().map(|one| (one.key, one.name))
}

/// The drawing for what a folder is for, where one says more than a folder.
pub(crate) fn of_purpose(purpose: SyncDevicePurpose) -> Option<&'static str> {
    match purpose {
        SyncDevicePurpose::CarStereo => Some("car_stereo"),
        SyncDevicePurpose::Phone => Some("phone"),
        SyncDevicePurpose::OtherPlayer => Some("player.other"),
        SyncDevicePurpose::PlainCopy => None,
    }
}

/// The drawing named by `key`, or by the longest of the words before its
/// last that names one.
fn find(key: &str) -> Option<&'static Drawing> {
    let mut key = key;
    loop {
        if let Some(found) = DRAWINGS.iter().find(|one| one.key == key) {
            return Some(found);
        }
        key = key.rsplit_once('.')?.0;
    }
}

/// The key of the drawing a device has.
pub(crate) fn key(icon: &SyncDeviceIcon, kind: SyncDeviceKind) -> &'static str {
    let plain = match kind {
        SyncDeviceKind::Player => "player.other",
        SyncDeviceKind::Folder => "folder",
    };
    icon.key
        .as_deref()
        .and_then(find)
        .or_else(|| find(&icon.default))
        .map_or(plain, |one| one.key)
}

/// A device's drawing, `side` points square.
pub(crate) fn draw(icon: &SyncDeviceIcon, kind: SyncDeviceKind, side: f32) -> Div {
    let key = key(icon, kind);
    let layers = find(key).map_or(&[][..], |one| one.layers);
    div()
        .relative()
        .flex_none()
        .size(px(side))
        .children(layers.iter().enumerate().map(|(at, (_, color))| {
            gpui::svg()
                .path(SharedString::from(format!("icons/devices/{key}/{at}.svg")))
                .absolute()
                .top_0()
                .left_0()
                .size(px(side))
                .text_color(rgba((color << 8) | 0xff))
        }))
}

/// The names of every layer's picture, as `icons.rs` serves them.
pub(crate) fn pictures() -> impl Iterator<Item = String> {
    DRAWINGS
        .iter()
        .flat_map(|one| (0..one.layers.len()).map(move |at| format!("devices/{}/{at}", one.key)))
}

/// The picture of one layer, by its name.
pub(crate) fn picture(name: &str) -> Option<String> {
    let (key, at) = name.strip_prefix("devices/")?.rsplit_once('/')?;
    let drawing = DRAWINGS.iter().find(|one| one.key == key)?;
    let (shape, _) = drawing.layers.get(at.parse::<usize>().ok()?)?;
    let shape = match shape {
        Shape::Rect(x, y, w, h, r) => {
            format!(r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}"/>"#)
        }
        Shape::Disc(x, y, r) => format!(r#"<circle cx="{x}" cy="{y}" r="{r}"/>"#),
        Shape::Path(d) => format!(r#"<path d="{d}"/>"#),
    };
    Some(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">{shape}</svg>"#
    ))
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource as _;

    use super::*;

    fn icon(key: Option<&str>, default: &str) -> SyncDeviceIcon {
        SyncDeviceIcon {
            key: key.map(str::to_owned),
            default: default.to_owned(),
        }
    }

    #[test]
    fn a_key_falls_back_to_its_words_then_the_default_then_the_kind() {
        use SyncDeviceKind::{Folder, Player};
        for (icon, kind, expected) in [
            (
                icon(Some("player.ipod_video.black"), "player.other"),
                Player,
                "player.ipod_video.black",
            ),
            // A colour not drawn yet is the model's.
            (
                icon(Some("player.ipod_video.red.u2"), "player.other"),
                Player,
                "player.ipod_video",
            ),
            // A model not drawn at all is the family's default.
            (
                icon(Some("zune.brown"), "player.ipod_video"),
                Player,
                "player.ipod_video",
            ),
            (icon(None, "player.ipod_video"), Player, "player.ipod_video"),
            // Nothing known.
            (
                icon(Some("player"), "player.new_thing"),
                Player,
                "player.other",
            ),
            (icon(None, ""), Folder, "folder"),
            (icon(Some("car_stereo"), "folder"), Folder, "car_stereo"),
        ] {
            assert_eq!(key(&icon, kind), expected, "{icon:?}");
        }
    }

    #[test]
    fn every_layer_is_served_as_a_picture_and_every_purpose_has_its_drawing() {
        let served = crate::icons::Icons.list("").unwrap_or_default();
        let mut count = 0;
        for name in pictures() {
            let path = format!("icons/{name}.svg");
            assert!(served.iter().any(|one| *one == path), "{path}");
            let svg = crate::icons::Icons.load(&path).ok().flatten();
            assert!(
                svg.is_some_and(|svg| svg.starts_with(b"<svg")),
                "{path} is a picture"
            );
            count += 1;
        }
        assert!(count > 20);
        assert_eq!(picture("devices/folder/9"), None);
        for purpose in [
            SyncDevicePurpose::CarStereo,
            SyncDevicePurpose::Phone,
            SyncDevicePurpose::OtherPlayer,
        ] {
            let key = of_purpose(purpose);
            assert!(key.is_some_and(|key| DRAWINGS.iter().any(|one| one.key == key)));
        }
        assert_eq!(of_purpose(SyncDevicePurpose::PlainCopy), None);
    }

    #[test]
    fn a_drawings_outline_shows_on_every_ground() {
        for one in DRAWINGS {
            let Some((_, outline)) = one.layers.first() else {
                unreachable!("{} has layers", one.key);
            };
            let outline = rgba((outline << 8) | 0xff);
            for ground in [0x1b1c1fff, 0x2d2e33ff, 0xf7f8faff, 0xffffffff] {
                let contrast = crate::accent::contrast(outline, rgba(ground));
                assert!(contrast >= 3., "{} on {ground:08x}: {contrast}", one.key);
            }
        }
    }
}
