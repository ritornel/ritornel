//! The devices' own small drawings, each a few flat shapes on a square of
//! 32 points, by the word path the contract names them with, such as
//! `player.ipod_video.black`. A key this client has no drawing for falls
//! back to the nearest it has: the words before the last, then the device's
//! default, then a plain player or folder ("Devices" in
//! docs/internals/desktop.md).
//!
//! # How a drawing is made
//!
//! Every drawing keeps to the same few rules, so that a new one sits among
//! the others as one of them. The tests at the foot of this file hold each
//! drawing to those that can be checked.
//!
//! - **The square.** 32 by 32 points, drawn from 26 points in the column to
//!   64 in the header. The thing is seen from the front, upright, in the
//!   middle of the square, and no shape comes nearer than 1.5 points to the
//!   square's sides. Nothing is thinner than 0.9 points, which is what
//!   still shows at 26.
//! - **The outline.** The first layer is the thing's whole shape in `EDGE`,
//!   and the second its body, 0.9 points inside that with corners 0.8
//!   tighter, so that the outline reads as a line of even weight. `EDGE`
//!   holds 3:1 on the light and the dark grounds, where a white body would
//!   be lost on one and a black body on the other. A thing in two parts, a
//!   stick and its plug, has an outline for each. Only a thing that is one
//!   strong colour, as the folder is, is its own outline.
//! - **Flat layers.** A layer is one rectangle, disc or path in one opaque
//!   colour, painted over those before it: no line, shade, fade or shadow.
//!   Depth is one layer on another, a wheel's middle on its wheel. A drawing
//!   has eight layers at most, and says what the thing is by its outline
//!   and two or three parts, not by its detail.
//! - **The colours.** A drawing looks the same in both appearances, as the
//!   thing it draws does. Bodies are the neutrals: white (`f3f3f1`), silver
//!   (`c9ccd2`, `b9bdc6`) and graphite (`26272b`, `2a2c31`). A screen is
//!   dark (`1c2632`) on a light body, and lit (`a9c4dd`, `7fa6cf`,
//!   `8fc2e6`) on a dark one. Parts are greys (`4d5057`, `5b5f67`,
//!   `9a9ea7`, `d5d7dc`). Beside those a drawing has one hue at most, and a
//!   muted one: the colour a thing is known by, a label, a lamp. A card's
//!   gold contacts are the one exception. A colourway is its model's
//!   drawing with another body, under the model's key and one more word.

use gpui::{Div, ParentElement, SharedString, Styled, div, px, rgba};
use ritornel_contract::{DeviceIcon, DeviceKind, DevicePurpose};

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

/// What a drawing is of, which its picker puts it under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Of {
    Player,
    Computer,
    Storage,
    Elsewhere,
    /// A CD drive, which is never one a device is given.
    Drive,
}

/// Those, in the picker's order, and what each is headed.
const GROUPS: [(Of, &str); 4] = [
    (Of::Player, "Players"),
    (Of::Computer, "Phones and computers"),
    (Of::Storage, "Storage"),
    (Of::Elsewhere, "Elsewhere"),
];

struct Drawing {
    key: &'static str,
    /// What its picker says.
    name: &'static str,
    of: Of,
    /// Drawn in order, the first at the back. The first is its outline.
    layers: &'static [Layer],
}

/// An iPod mini, in the colour of its body.
const fn ipod_mini(body: u32) -> [Layer; 5] {
    [
        (Shape::Rect(9., 3., 14., 26., 3.4), EDGE),
        (Shape::Rect(9.9, 3.9, 12.2, 24.2, 2.6), body),
        (Shape::Rect(11.4, 6., 9.2, 6.8, 0.8), 0x1c2632),
        (Shape::Disc(16., 20.8, 4.6), 0xf3f3f1),
        (Shape::Disc(16., 20.8, 1.6), 0xd5d7dc),
    ]
}

const IPOD_MINI: [Layer; 5] = ipod_mini(0xc9ccd2);
const IPOD_MINI_BLUE: [Layer; 5] = ipod_mini(0x86b3da);
const IPOD_MINI_PINK: [Layer; 5] = ipod_mini(0xe3a6c0);
const IPOD_MINI_GREEN: [Layer; 5] = ipod_mini(0xa8cd82);

const DRAWINGS: &[Drawing] = &[
    Drawing {
        key: "player.ipod_video",
        name: "iPod, white",
        of: Of::Player,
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
        of: Of::Player,
        layers: &[
            (Shape::Rect(7., 1.5, 18., 29., 3.4), EDGE),
            (Shape::Rect(7.9, 2.4, 16.2, 27.2, 2.6), 0x26272b),
            (Shape::Rect(9.6, 4.4, 12.8, 9.6, 0.9), 0xa9c4dd),
            (Shape::Disc(16., 21.8, 5.4), 0x4d5057),
            (Shape::Disc(16., 21.8, 1.9), 0x26272b),
        ],
    },
    Drawing {
        key: "player.ipod_mini",
        name: "iPod mini, silver",
        of: Of::Player,
        layers: &IPOD_MINI,
    },
    Drawing {
        key: "player.ipod_mini.blue",
        name: "iPod mini, blue",
        of: Of::Player,
        layers: &IPOD_MINI_BLUE,
    },
    Drawing {
        key: "player.ipod_mini.pink",
        name: "iPod mini, pink",
        of: Of::Player,
        layers: &IPOD_MINI_PINK,
    },
    Drawing {
        key: "player.ipod_mini.green",
        name: "iPod mini, green",
        of: Of::Player,
        layers: &IPOD_MINI_GREEN,
    },
    Drawing {
        key: "player.ipod_nano",
        name: "iPod nano",
        of: Of::Player,
        layers: &[
            (Shape::Rect(10., 2., 12., 28., 2.8), EDGE),
            (Shape::Rect(10.9, 2.9, 10.2, 26.2, 2.), 0x26272b),
            (Shape::Rect(12.2, 4.6, 7.6, 10.6, 0.7), 0xa9c4dd),
            (Shape::Disc(16., 22.3, 3.9), 0x4d5057),
            (Shape::Disc(16., 22.3, 1.4), 0x26272b),
        ],
    },
    Drawing {
        key: "player.ipod_shuffle",
        name: "iPod shuffle",
        of: Of::Player,
        layers: &[
            (Shape::Rect(6.5, 6.5, 19., 19., 3.8), EDGE),
            (Shape::Rect(7.4, 7.4, 17.2, 17.2, 3.), 0xc9ccd2),
            (Shape::Disc(16., 16., 6.2), 0xf3f3f1),
            (Shape::Disc(16., 16., 2.5), 0xc9ccd2),
        ],
    },
    Drawing {
        key: "player.other",
        name: "Player",
        of: Of::Player,
        layers: &[
            (Shape::Rect(8., 2.5, 16., 27., 3.4), EDGE),
            (Shape::Rect(8.9, 3.4, 14.2, 25.2, 2.6), 0xb9bdc6),
            (Shape::Rect(10.6, 5.2, 10.8, 13.4, 1.), 0x1f2a36),
            (Shape::Disc(12.6, 24., 1.5), 0x4d5057),
            (Shape::Disc(16., 24., 1.5), 0x4d5057),
            (Shape::Disc(19.4, 24., 1.5), 0x4d5057),
        ],
    },
    // A small player that is nearly all screen, with a volume wheel at its
    // side: what it shows is a cover and how far its track has come.
    Drawing {
        key: "player.touch",
        name: "Touchscreen player",
        of: Of::Player,
        layers: &[
            (Shape::Rect(7., 3., 17., 26., 3.), EDGE),
            (Shape::Rect(22.6, 6.4, 3.6, 6., 1.4), EDGE),
            (Shape::Rect(7.9, 3.9, 15.2, 24.2, 2.2), 0x26272b),
            (Shape::Rect(23.5, 7.3, 1.8, 4.2, 0.7), 0xc9a45c),
            (Shape::Rect(9.3, 5.4, 12.4, 21.2, 1.), 0x1c2632),
            (Shape::Rect(10.7, 7., 9.6, 9.6, 0.8), 0x7fa6cf),
            (Shape::Rect(10.7, 19.4, 9.6, 1.2, 0.6), 0x5b5f67),
            (Shape::Rect(10.7, 19.4, 5.2, 1.2, 0.6), 0xd5d7dc),
        ],
    },
    // The cassette player it began with: blue under a silver top, the tape
    // behind its window, and the orange button.
    Drawing {
        key: "player.walkman",
        name: "Walkman",
        of: Of::Player,
        layers: &[
            (Shape::Rect(6.5, 3., 19., 26., 2.6), EDGE),
            (Shape::Rect(7.4, 3.9, 17.2, 24.2, 1.8), 0x4a6a9c),
            (
                Shape::Path(
                    "M9.2 3.9h13.6a1.8 1.8 0 0 1 1.8 1.8v3.6H7.4V5.7a1.8 1.8 0 0 1 1.8-1.8z",
                ),
                0xc9ccd2,
            ),
            (Shape::Rect(10., 13.8, 12., 9.6, 1.), 0x1c2632),
            (Shape::Disc(13.3, 18.6, 1.8), 0xd5d7dc),
            (Shape::Disc(18.7, 18.6, 1.8), 0xd5d7dc),
            (Shape::Disc(21.3, 6.6, 1.2), 0xe08a3c),
        ],
    },
    Drawing {
        key: "player.zune",
        name: "Zune",
        of: Of::Player,
        layers: &[
            (Shape::Rect(7., 2., 18., 28., 2.8), EDGE),
            (Shape::Rect(7.9, 2.9, 16.2, 26.2, 2.), 0x5a4433),
            (Shape::Rect(9.5, 4.6, 13., 13.6, 0.8), 0xa9c4dd),
            (Shape::Rect(12.8, 20.3, 6.4, 6.4, 1.9), 0x2c211a),
            (Shape::Disc(10.4, 23.5, 1.1), 0x2c211a),
            (Shape::Disc(21.6, 23.5, 1.1), 0x2c211a),
        ],
    },
    // The smallest of them: a wide screen over a square pad.
    Drawing {
        key: "player.sansa",
        name: "Sansa",
        of: Of::Player,
        layers: &[
            (Shape::Rect(8.5, 5., 15., 22., 3.), EDGE),
            (Shape::Rect(9.4, 5.9, 13.2, 20.2, 2.2), 0x26272b),
            (Shape::Rect(10.9, 7.6, 10.2, 6., 0.8), 0x8fc2e6),
            (Shape::Rect(11.5, 15.8, 9., 8.6, 2.2), 0x4d5057),
            (Shape::Rect(14.2, 18.4, 3.6, 3.4, 1.), 0x26272b),
        ],
    },
    Drawing {
        key: "phone",
        name: "Phone",
        of: Of::Computer,
        layers: &[
            (Shape::Rect(9., 1.5, 14., 29., 3.2), EDGE),
            (Shape::Rect(9.9, 2.4, 12.2, 27.2, 2.4), 0x25272c),
            (Shape::Rect(10.8, 4.6, 10.4, 21.4, 0.8), 0x7fa6cf),
            (Shape::Rect(14., 27.2, 4., 0.9, 0.45), 0x82858c),
        ],
    },
    Drawing {
        key: "tablet",
        name: "Tablet",
        of: Of::Computer,
        layers: &[
            (Shape::Rect(5., 2.5, 22., 27., 2.8), EDGE),
            (Shape::Rect(5.9, 3.4, 20.2, 25.2, 2.), 0x25272c),
            (Shape::Rect(7.7, 5.2, 16.6, 21.6, 0.8), 0x7fa6cf),
        ],
    },
    Drawing {
        key: "laptop",
        name: "Laptop",
        of: Of::Computer,
        layers: &[
            (Shape::Rect(5., 6., 22., 16.4, 2.), EDGE),
            (Shape::Rect(5.9, 6.9, 20.2, 14.6, 1.2), 0x25272c),
            (Shape::Rect(7.3, 8.3, 17.4, 11.6, 0.5), 0x7fa6cf),
            (Shape::Rect(1.8, 21., 28.4, 4.8, 1.8), EDGE),
            (Shape::Rect(2.7, 21.9, 26.6, 3., 1.), 0xc9ccd2),
            (Shape::Rect(13.2, 21.9, 5.6, 1.1, 0.55), 0x9a9ea7),
        ],
    },
    Drawing {
        key: "sd_card",
        name: "Memory card",
        of: Of::Storage,
        layers: &[
            (
                Shape::Path("M9 2h10.2L26 8.4V28a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2z"),
                EDGE,
            ),
            (
                Shape::Path(
                    "M9.2 2.9h9.6l6.3 5.9v18.8a1.5 1.5 0 0 1-1.5 1.5H9.4a1.5 1.5 0 0 \
                        1-1.5-1.5V4.4a1.5 1.5 0 0 1 1.3-1.5z",
                ),
                0x2a2c31,
            ),
            (Shape::Rect(10., 4.6, 1.6, 4.2, 0.4), 0xd8b65a),
            (Shape::Rect(13., 4.6, 1.6, 4.2, 0.4), 0xd8b65a),
            (Shape::Rect(16., 4.6, 1.6, 4.2, 0.4), 0xd8b65a),
            (Shape::Rect(10., 14., 13., 11., 1.), 0x5d8fd0),
        ],
    },
    // Smaller than the card above, with the step and the notch in its side.
    Drawing {
        key: "microsd_card",
        name: "microSD card",
        of: Of::Storage,
        layers: &[
            (
                Shape::Path(
                    "M10.2 5h9.6A1.2 1.2 0 0 1 21 6.2V10l2 2v2.2l-1 1v1.4l1 1v8.2a1.2 1.2 0 \
                        0 1-1.2 1.2H10.2A1.2 1.2 0 0 1 9 25.8V6.2A1.2 1.2 0 0 1 10.2 5z",
                ),
                EDGE,
            ),
            (
                Shape::Path(
                    "M10.3 5.9h9.4a.4.4 0 0 1 .4.4v4.1l2 2v1.4l-1 1V17l1 1v7.7a.4.4 0 0 \
                        1-.4.4H10.3a.4.4 0 0 1-.4-.4V6.3a.4.4 0 0 1 .4-.4z",
                ),
                0x2a2c31,
            ),
            (Shape::Rect(11.1, 7.3, 1.5, 3.8, 0.4), 0xd8b65a),
            (Shape::Rect(13.6, 7.3, 1.5, 3.8, 0.4), 0xd8b65a),
            (Shape::Rect(16.1, 7.3, 1.5, 3.8, 0.4), 0xd8b65a),
            (Shape::Rect(11.3, 18.6, 8.6, 5.6, 0.8), 0xc4504f),
        ],
    },
    Drawing {
        key: "usb_stick",
        name: "USB stick",
        of: Of::Storage,
        layers: &[
            (Shape::Rect(11.5, 2., 9., 9.5, 0.8), EDGE),
            (Shape::Rect(12.4, 2.9, 7.2, 8., 0.3), 0xd9dbe0),
            (Shape::Rect(13.6, 5., 1.6, 2., 0.2), 0x4d5057),
            (Shape::Rect(16.8, 5., 1.6, 2., 0.2), 0x4d5057),
            (Shape::Rect(9., 10.5, 14., 19.5, 2.4), EDGE),
            (Shape::Rect(9.9, 11.4, 12.2, 17.7, 1.7), 0x3f5878),
        ],
    },
    // A drive in its case: a darker foot, and the lamp that says it is on.
    Drawing {
        key: "drive",
        name: "External drive",
        of: Of::Storage,
        layers: &[
            (Shape::Rect(6., 3., 20., 26., 3.2), EDGE),
            (Shape::Rect(6.9, 3.9, 18.2, 24.2, 2.4), 0xc9ccd2),
            (
                Shape::Path("M6.9 21.2h18.2v4.5a2.4 2.4 0 0 1-2.4 2.4H9.3a2.4 2.4 0 0 1-2.4-2.4z"),
                0x9a9ea7,
            ),
            (Shape::Rect(9.6, 24.1, 6.4, 1.2, 0.6), 0x4d5057),
            (Shape::Disc(21.6, 24.7, 1.1), 0x5d8fd0),
        ],
    },
    Drawing {
        key: "folder",
        name: "Folder",
        of: Of::Storage,
        layers: &[
            (
                Shape::Path(
                    "M2 8.2A2.2 2.2 0 0 1 4.2 6h7.3c.7 0 1.3.3 1.7.8L14.8 9H28a2 2 0 0 1 2 \
                        2v13.8A2.2 2.2 0 0 1 27.8 27H4.2A2.2 2.2 0 0 1 2 24.8z",
                ),
                0x3f86c9,
            ),
            (Shape::Rect(2., 11.2, 28., 15.8, 2.2), 0x5b9fdd),
        ],
    },
    Drawing {
        key: "car_stereo",
        name: "Car stereo",
        of: Of::Elsewhere,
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
        key: "speaker",
        name: "Speaker",
        of: Of::Elsewhere,
        layers: &[
            (Shape::Rect(7.5, 2.5, 17., 27., 2.8), EDGE),
            (Shape::Rect(8.4, 3.4, 15.2, 25.2, 2.), 0x2a2c31),
            (Shape::Disc(16., 9.4, 2.7), 0x5b5f67),
            (Shape::Disc(16., 9.4, 1.), 0x9a9ea7),
            (Shape::Disc(16., 20.4, 5.3), 0x5b5f67),
            (Shape::Disc(16., 20.4, 3.2), 0x2a2c31),
            (Shape::Disc(16., 20.4, 1.3), 0x9a9ea7),
        ],
    },
    // A slim drive seen from above: its lid with the disc under it, and the
    // front with its button.
    Drawing {
        key: "cd_drive",
        name: "CD drive",
        of: Of::Drive,
        layers: &[
            (Shape::Rect(2.5, 5., 27., 22., 2.8), EDGE),
            (Shape::Rect(3.4, 5.9, 25.2, 20.2, 2.), 0x2a2c31),
            (Shape::Disc(16., 14.2, 6.6), 0x9a9ea7),
            (Shape::Disc(16., 14.2, 5.6), 0x4d5057),
            (Shape::Disc(16., 14.2, 1.6), 0xd5d7dc),
            (Shape::Rect(3.4, 22.6, 25.2, 1., 0.), 0x5b5f67),
            (Shape::Rect(23.6, 24., 2.8, 1., 0.5), 0x9a9ea7),
        ],
    },
    // A tape: its label, the window onto its two reels, and the foot the
    // heads reach in at.
    Drawing {
        key: "cassette",
        name: "Cassette",
        of: Of::Elsewhere,
        layers: &[
            (Shape::Rect(2.5, 7., 27., 18., 2.4), EDGE),
            (Shape::Rect(3.4, 7.9, 25.2, 16.2, 1.6), 0x2a2c31),
            (Shape::Rect(5.4, 9.8, 21.2, 9.8, 1.), 0xe9e6dc),
            (Shape::Rect(9.6, 12.2, 12.8, 5., 2.5), 0x2a2c31),
            (Shape::Disc(12.5, 14.7, 1.5), 0xe9e6dc),
            (Shape::Disc(19.5, 14.7, 1.5), 0xe9e6dc),
            (Shape::Path("M9.6 24.1l1.5-3h9.8l1.5 3z"), 0x5b5f67),
            (Shape::Rect(5.4, 9.8, 21.2, 1.4, 0.7), 0xe08a3c),
        ],
    },
];

/// The drawings a device can be given, by key and by name, under what each
/// is a drawing of, in the picker's order.
pub(crate) fn groups() -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
    GROUPS
        .iter()
        .map(|(of, heading)| {
            let drawings = DRAWINGS
                .iter()
                .filter(|one| one.of == *of)
                .map(|one| (one.key, one.name))
                .collect();
            (*heading, drawings)
        })
        .collect()
}

use crate::layout::Step;

/// The drawing beside `from` in the picker, where each group stands in
/// rows of `across` under its heading: left and right go through them all
/// in order, and up and down to the row over or under, a heading or not,
/// as near the same place in it as it has one. At an end it stays.
pub(crate) fn beside(from: &'static str, step: Step, across: usize) -> &'static str {
    let rows: Vec<Vec<&'static str>> = groups()
        .iter()
        .flat_map(|(_, group)| group.chunks(across.max(1)))
        .map(|row| row.iter().map(|(key, _)| *key).collect())
        .collect();
    let at = rows.iter().enumerate().find_map(|(row, keys)| {
        let column = keys.iter().position(|key| *key == from)?;
        Some((row, column))
    });
    let Some((row, column)) = at else {
        return from;
    };
    let in_row = |row: Option<usize>, column: usize| {
        let keys = rows.get(row?)?;
        keys.get(column.min(keys.len().saturating_sub(1))).copied()
    };
    let to = match step {
        Step::Left => match column.checked_sub(1) {
            Some(column) => in_row(Some(row), column),
            None => in_row(row.checked_sub(1), usize::MAX),
        },
        Step::Right => match rows.get(row).filter(|keys| column + 1 < keys.len()) {
            Some(_) => in_row(Some(row), column + 1),
            None => in_row(Some(row + 1), 0),
        },
        Step::Up => in_row(row.checked_sub(1), column),
        Step::Down => in_row(Some(row + 1), column),
    };
    to.unwrap_or(from)
}

/// The drawing for what a folder is for, where one says more than a folder.
pub(crate) fn of_purpose(purpose: DevicePurpose) -> Option<&'static str> {
    match purpose {
        DevicePurpose::CarStereo => Some("car_stereo"),
        DevicePurpose::Phone => Some("phone"),
        DevicePurpose::OtherPlayer => Some("player.other"),
        DevicePurpose::PlainCopy => None,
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
pub(crate) fn key(icon: &DeviceIcon, kind: DeviceKind) -> &'static str {
    let plain = match kind {
        DeviceKind::Portable => "player.other",
        DeviceKind::Folder => "folder",
    };
    icon.key
        .as_deref()
        .and_then(find)
        .or_else(|| find(&icon.default))
        .map_or(plain, |one| one.key)
}

/// A device's drawing, `side` points square.
pub(crate) fn draw(icon: &DeviceIcon, kind: DeviceKind, side: f32) -> Div {
    draw_keyed(key(icon, kind), side)
}

/// The drawing `key` names, `side` points square.
pub(crate) fn draw_keyed(key: &'static str, side: f32) -> Div {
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

    fn icon(key: Option<&str>, default: &str) -> DeviceIcon {
        DeviceIcon {
            key: key.map(str::to_owned),
            default: default.to_owned(),
        }
    }

    #[test]
    fn a_key_falls_back_to_its_words_then_the_default_then_the_kind() {
        use DeviceKind::{Folder, Portable};
        for (icon, kind, expected) in [
            (
                icon(Some("player.ipod_video.black"), "player.other"),
                Portable,
                "player.ipod_video.black",
            ),
            // A colour not drawn yet is the model's.
            (
                icon(Some("player.ipod_video.red.u2"), "player.other"),
                Portable,
                "player.ipod_video",
            ),
            // A model not drawn at all is the family's default.
            (
                icon(Some("zune.brown"), "player.ipod_video"),
                Portable,
                "player.ipod_video",
            ),
            (
                icon(None, "player.ipod_video"),
                Portable,
                "player.ipod_video",
            ),
            // Nothing known.
            (
                icon(Some("player"), "player.new_thing"),
                Portable,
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
            DevicePurpose::CarStereo,
            DevicePurpose::Phone,
            DevicePurpose::OtherPlayer,
        ] {
            let key = of_purpose(purpose);
            assert!(key.is_some_and(|key| DRAWINGS.iter().any(|one| one.key == key)));
        }
        assert_eq!(of_purpose(DevicePurpose::PlainCopy), None);
    }

    /// The square a shape takes up, for those that say so in numbers.
    fn bounds(shape: &Shape) -> Option<(f32, f32, f32, f32)> {
        match *shape {
            Shape::Rect(x, y, w, h, _) => Some((x, y, x + w, y + h)),
            Shape::Disc(x, y, r) => Some((x - r, y - r, x + r, y + r)),
            Shape::Path(_) => None,
        }
    }

    #[test]
    fn the_drawings_devices_already_have_are_still_there_and_each_is_under_a_heading() {
        // A key is kept by the server for as long as the device is.
        for key in [
            "player.ipod_video",
            "player.ipod_video.black",
            "player.other",
            "phone",
            "car_stereo",
            "usb_stick",
            "sd_card",
            "folder",
        ] {
            assert!(DRAWINGS.iter().any(|one| one.key == key), "{key}");
        }
        let grouped: Vec<_> = groups().into_iter().flat_map(|(_, group)| group).collect();
        // A CD drive has a drawing of its own, and no device is given it.
        let pickable = DRAWINGS.iter().filter(|one| one.of != Of::Drive).count();
        assert_eq!(grouped.len(), pickable);
        assert!(groups().iter().all(|(_, group)| !group.is_empty()));
        let unique = |of: fn(&(&'static str, &'static str)) -> &'static str| {
            grouped
                .iter()
                .map(of)
                .collect::<std::collections::HashSet<_>>()
        };
        assert_eq!(unique(|(key, _)| key).len(), pickable, "keys");
        assert_eq!(unique(|(_, name)| name).len(), pickable, "names");
        // A colourway is found under its model, which is drawn too.
        for one in DRAWINGS {
            let mut key = one.key;
            while let Some((model, _)) = key.rsplit_once('.') {
                assert!(
                    model == "player" || DRAWINGS.iter().any(|other| other.key == model),
                    "{} has no {model}",
                    one.key
                );
                key = model;
            }
        }
    }

    #[test]
    fn the_keys_go_among_the_pickers_drawings_by_row_and_stay_at_its_ends() {
        use Step::{Down, Left, Right, Up};
        let all: Vec<&'static str> = groups()
            .into_iter()
            .flat_map(|(_, group)| group)
            .map(|(key, _)| key)
            .collect();
        // Right goes through every one in order and stays at the last, and
        // left comes back the same way.
        let mut at = all.first().copied().unwrap_or_default();
        for expected in all.iter().skip(1) {
            at = beside(at, Right, 7);
            assert_eq!(at, *expected);
        }
        assert_eq!(beside(at, Right, 7), at);
        for expected in all.iter().rev().skip(1) {
            at = beside(at, Left, 7);
            assert_eq!(at, *expected);
        }
        assert_eq!(beside(at, Left, 7), at);
        assert_eq!(beside(at, Up, 7), at);
        // Down keeps its place in the row, through a heading too, and goes
        // no further along a shorter row than its end.
        assert_eq!(beside("player.ipod_video", Down, 7), "player.ipod_shuffle");
        assert_eq!(beside("player.ipod_nano", Down, 7), "player.sansa");
        assert_eq!(beside("player.ipod_shuffle", Down, 7), "phone");
        assert_eq!(beside("player.sansa", Down, 7), "laptop");
        assert_eq!(beside("laptop", Up, 7), "player.touch");
        assert_eq!(beside("cassette", Down, 7), "cassette");
        // One that is not among them goes nowhere.
        assert_eq!(beside("no.such", Right, 7), "no.such");
    }

    #[test]
    fn every_drawing_keeps_to_how_a_drawing_is_made() {
        for one in DRAWINGS {
            let layers = one.layers;
            assert!((2..=8).contains(&layers.len()), "{} layers", one.key);
            for (shape, _) in layers {
                let Some((left, top, right, bottom)) = bounds(shape) else {
                    continue;
                };
                // Within the square, clear of its sides, and thick enough
                // to show in the column.
                assert!(
                    left >= 1.5 && top >= 1.5 && right <= 30.5 && bottom <= 30.5,
                    "{} leaves the square: {shape:?}",
                    one.key
                );
                assert!(
                    right - left > 0.89 && bottom - top > 0.89,
                    "{} is too thin: {shape:?}",
                    one.key
                );
            }
            // A body lies 0.9 points inside its outline, all the way round.
            // A thing in two parts tucks one under the other, and one that
            // is its own outline has none.
            let edges = layers.iter().filter(|(_, color)| *color == EDGE).count();
            let (Some(outline), Some(body)) = (
                layers.first().and_then(|(shape, _)| bounds(shape)),
                layers.get(1).and_then(|(shape, _)| bounds(shape)),
            ) else {
                continue;
            };
            if edges != 1 || layers.first().is_some_and(|(_, color)| *color != EDGE) {
                continue;
            }
            let inset = [
                body.0 - outline.0,
                body.1 - outline.1,
                outline.2 - body.2,
                outline.3 - body.3,
            ];
            assert!(
                inset.iter().all(|inset| (inset - 0.9).abs() < 0.01),
                "{}: {inset:?}",
                one.key
            );
        }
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
