//! Click-wheel models by order number. Claim only the order numbers we can identify.
//! Several models have no screen for covers. Other models need their own
//! library formats even when the volume also has a file called iTunesDB.

pub(crate) type Frames = [(u32, u32); 2];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Model {
    pub(crate) name: &'static str,
    pub(crate) family: &'static str,
    pub(crate) frames: Option<Frames>,
    pub(crate) codes: &'static [&'static str],
}

pub(crate) const MODELS: &[Model] = &[
    Model {
        name: "iPod mini",
        family: "ipod_mini",
        frames: None,
        codes: &["9160", "9434", "9435", "9436", "9437"],
    },
    Model {
        name: "iPod mini (2nd generation)",
        family: "ipod_mini_2",
        frames: None,
        codes: &[
            "9800", "9801", "9802", "9803", "9804", "9805", "9806", "9807",
        ],
    },
    Model {
        name: "iPod (4th generation)",
        family: "ipod_4",
        frames: None,
        codes: &["9282", "9268", "9787", "9788"],
    },
    Model {
        name: "iPod photo",
        family: "ipod_photo",
        frames: Some([(1017, 56), (1016, 140)]),
        codes: &["A079", "9828", "9829"],
    },
    Model {
        name: "iPod Video",
        family: "ipod_video",
        frames: Some([(1028, 100), (1029, 200)]),
        codes: &[
            "A002", "A003", "A146", "A147", "A452", "A444", "A446", "A448", "A450", "A664",
        ],
    },
    Model {
        name: "iPod nano",
        family: "ipod_nano",
        frames: Some([(1031, 42), (1027, 100)]),
        codes: &["A004", "A005", "A099", "A107", "A350", "A352"],
    },
    Model {
        name: "iPod nano (2nd generation)",
        family: "ipod_nano_2",
        frames: Some([(1031, 42), (1027, 100)]),
        codes: &["A477", "A478", "A426", "A427", "A428"],
    },
];

pub(crate) fn identify(code: &str) -> Option<Model> {
    let code = code.strip_prefix('M').unwrap_or(code);
    MODELS.iter().find(|m| m.codes.contains(&code)).copied()
}
