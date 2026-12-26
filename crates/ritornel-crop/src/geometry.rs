//! Where a portrait and a header are cut.

use image::DynamicImage;

/// Raised when the model or a rule here changes what is cut, so that a stored
/// crop can be told from a current one.
pub const CROP_RULE_VERSION: u32 = 1;
/// The least score that says a picture has a face.
pub const FACE_THRESHOLD: f32 = 0.6;
/// The least score that places a crop, unless no face reaches it.
pub const FRAMING_THRESHOLD: f32 = 0.8;

/// How many times larger YuNet's box is than the face size that [`ROOM`] is
/// measured in.
const LARGER: f64 = 1.2;
/// How far the middle of YuNet's box is above the face's own, in face sizes.
const ABOVE: f64 = 0.057;
/// A face counts when it is at least this share of the largest one's size. A
/// smaller one is in a crowd or on a poster.
const LIKE: f64 = 0.4;
/// The side of a portrait, in face sizes: room for the hair and the chin.
const ROOM: f64 = 2.5;
/// How many times as wide as it is tall a header is.
const HEADER_ASPECT: f64 = 3.0;
/// How far down a header is cut: 0 is the top, 1 the bottom.
const HEADER_TOP_SHARE: f64 = 0.1;

/// Where a face is, in fractions of the picture, and how sure the detector is
/// of it, from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Face {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub score: f32,
}

/// A part of a picture, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    /// This part of the picture, less whatever lies outside it.
    #[must_use]
    pub fn apply(&self, image: &DynamicImage) -> DynamicImage {
        image.crop_imm(self.x, self.y, self.width, self.height)
    }
}

/// Whether any of these scores enough to be a face.
#[must_use]
pub fn has_face(faces: &[Face]) -> bool {
    faces.iter().any(|face| face.score >= FACE_THRESHOLD)
}

/// The square to show as a round portrait: around the face when exactly one
/// counts, and otherwise the largest from the middle. `None` when the picture
/// is empty.
#[must_use]
pub fn portrait_crop(width: u32, height: u32, faces: &[Face]) -> Option<CropRect> {
    let shorter = width.min(height);
    if shorter == 0 {
        return None;
    }
    let (side, x, y) = match framing(width, height, faces).as_slice() {
        [face] => {
            let side = ((ROOM * face.size).round() as u32).clamp(1, shorter);
            // A cast from a negative number gives 0.
            let start = |middle: f64| (middle - f64::from(side) / 2.0).round() as u32;
            let x = start(face.x).min(width - side);
            (side, x, start(face.y).min(height - side))
        }
        _ => (shorter, (width - shorter) / 2, (height - shorter) / 2),
    };
    Some(CropRect {
        x,
        y,
        width: side,
        height: side,
    })
}

/// The band to show across the top of a page: as wide as the picture allows and
/// cut near the top, where heads are. `None` when the picture is empty.
#[must_use]
pub fn header_crop(width: u32, height: u32) -> Option<CropRect> {
    if width == 0 || height == 0 {
        return None;
    }
    let (across, down) = (f64::from(width), f64::from(height));
    let band_width = across.min(down * HEADER_ASPECT);
    let band_height = down.min(across / HEADER_ASPECT);
    let crop_width = (band_width.round() as u32).max(1);
    let crop_height = (band_height.round() as u32).max(1);
    let x = ((across - band_width) / 2.0).round() as u32;
    let y = ((down - band_height) * HEADER_TOP_SHARE).round() as u32;
    Some(CropRect {
        x: x.min(width - crop_width),
        y: y.min(height - crop_height),
        width: crop_width,
        height: crop_height,
    })
}

/// The middle of a face and its size, in pixels.
struct Framed {
    x: f64,
    y: f64,
    size: f64,
}

/// The faces that a portrait is cut by: the sure ones, or else the surest, less
/// those too small beside the largest.
fn framing(width: u32, height: u32, faces: &[Face]) -> Vec<Framed> {
    let surest = faces.iter().map(|face| face.score).fold(0.0, f32::max);
    let least = surest.clamp(FACE_THRESHOLD, FRAMING_THRESHOLD);
    let (across, down) = (f64::from(width), f64::from(height));
    let mut framed: Vec<Framed> = faces
        .iter()
        .filter(|face| face.score >= least)
        .map(|face| {
            let (face_width, face_height) = (f64::from(face.width), f64::from(face.height));
            let lower = ABOVE * face_height / LARGER;
            Framed {
                x: (f64::from(face.x) + face_width / 2.0) * across,
                y: (f64::from(face.y) + face_height / 2.0 + lower) * down,
                size: (face_width * across).max(face_height * down) / LARGER,
            }
        })
        .collect();
    let largest = framed.iter().map(|face| face.size).fold(0.0, f64::max);
    framed.retain(|face| face.size >= LIKE * largest);
    framed
}

#[cfg(test)]
mod tests {
    use super::*;

    const CENTRE: CropRect = rect(0, 200, 600, 600);

    const fn rect(x: u32, y: u32, width: u32, height: u32) -> CropRect {
        CropRect {
            x,
            y,
            width,
            height,
        }
    }

    fn face(x: f32, y: f32, side: f32, score: f32) -> Face {
        Face {
            x,
            y,
            width: side,
            height: side,
            score,
        }
    }

    /// In a 1000 by 1000 picture its size is 100, so its portrait is 250 across.
    fn solo(score: f32) -> Face {
        face(0.24, 0.34, 0.12, score)
    }

    #[test]
    fn face_starts_at_its_threshold() {
        assert!(!has_face(&[]));
        assert!(!has_face(&[solo(0.59)]));
        assert!(has_face(&[solo(0.59), solo(0.60)]));
    }

    #[test]
    fn portrait_without_face_is_centre_square() {
        let cut = |width, height| portrait_crop(width, height, &[]);
        assert_eq!(cut(1, 1), Some(rect(0, 0, 1, 1)));
        assert_eq!(cut(17, 31), Some(rect(0, 7, 17, 17)));
        assert_eq!(cut(1920, 1080), Some(rect(420, 0, 1080, 1080)));
        assert_eq!(cut(400, 1000), Some(rect(0, 300, 400, 400)));
        assert_eq!(portrait_crop(600, 1000, &[solo(0.59)]), Some(CENTRE));
    }

    #[test]
    fn portrait_is_centred_on_a_single_face() {
        // The face's middle is 0.057 of its size below the box's: (300, 405.7).
        let crop = portrait_crop(1000, 1000, &[solo(0.9)]);
        assert_eq!(crop, Some(rect(175, 281, 250, 250)));
    }

    #[test]
    fn portrait_stays_inside_the_picture() {
        let cut = |width, x, y, side| portrait_crop(width, 1000, &[face(x, y, side, 0.9)]);
        assert_eq!(cut(1000, 0.0, 0.0, 0.12), Some(rect(0, 0, 250, 250)));
        assert_eq!(cut(1000, 0.88, 0.88, 0.12), Some(rect(750, 750, 250, 250)));
        // A close face takes the whole width, and still sets the height.
        assert_eq!(cut(600, 0.1, 0.1, 0.8), Some(rect(0, 238, 600, 600)));
    }

    #[test]
    fn small_face_beside_a_large_one_is_ignored() {
        let small = face(0.8, 0.1, 0.047, 0.95);
        assert_eq!(
            portrait_crop(1000, 1000, &[solo(0.9), small]),
            Some(rect(175, 281, 250, 250))
        );
    }

    #[test]
    fn faces_of_like_size_give_centre_square() {
        let other = face(0.7, 0.3, 0.049, 0.95);
        for faces in [vec![solo(0.9), other], vec![solo(0.9), other, other]] {
            assert_eq!(
                portrait_crop(1000, 1000, &faces),
                Some(rect(0, 0, 1000, 1000))
            );
        }
        let pair = [solo(0.9), solo(0.9)];
        assert_eq!(portrait_crop(600, 1000, &pair), Some(CENTRE));
    }

    #[test]
    fn unsure_face_places_a_portrait_only_when_none_is_sure() {
        let cut = |faces: &[Face]| portrait_crop(1000, 1000, faces);
        let unsure = face(0.6, 0.6, 0.12, 0.7);
        assert_eq!(cut(&[solo(0.8), unsure]), Some(rect(175, 281, 250, 250)));
        assert_eq!(cut(&[solo(0.65), unsure]), Some(rect(535, 541, 250, 250)));
        assert_eq!(cut(&[solo(0.6)]), Some(rect(175, 281, 250, 250)));
        // Two that are as sure as each other are two faces.
        assert_eq!(cut(&[solo(0.7), unsure]), Some(rect(0, 0, 1000, 1000)));
    }

    #[test]
    fn broken_face_still_gives_a_crop_inside_the_picture() {
        for value in [f32::NAN, f32::INFINITY, f32::MIN, f32::MAX, -1.0, 0.0] {
            for (width, height) in [(1, 1), (17, 31), (1920, 1080), (u32::MAX, u32::MAX)] {
                let crop = portrait_crop(width, height, &[face(value, value, value, 0.9)]).unwrap();
                assert!(crop.width >= 1 && crop.width == crop.height);
                assert!(crop.x <= width - crop.width && crop.y <= height - crop.height);
            }
        }
    }

    #[test]
    fn header_is_three_to_one_and_a_tenth_down() {
        assert_eq!(header_crop(1920, 1080), Some(rect(0, 44, 1920, 640)));
        assert_eq!(header_crop(900, 900), Some(rect(0, 60, 900, 300)));
        assert_eq!(header_crop(600, 1000), Some(rect(0, 80, 600, 200)));
        assert_eq!(header_crop(3000, 1000), Some(rect(0, 0, 3000, 1000)));
        assert_eq!(header_crop(4000, 1000), Some(rect(500, 0, 3000, 1000)));
    }

    #[test]
    fn header_of_a_tiny_picture_is_inside_it() {
        assert_eq!(header_crop(1, 1), Some(rect(0, 0, 1, 1)));
        assert_eq!(header_crop(17, 31), Some(rect(0, 3, 17, 6)));
        assert_eq!(header_crop(1, 1000), Some(rect(0, 100, 1, 1)));
        assert_eq!(header_crop(1000, 1), Some(rect(499, 0, 3, 1)));
    }

    #[test]
    fn empty_picture_has_no_crop() {
        for (width, height) in [(0, 0), (0, 10), (10, 0)] {
            assert_eq!(portrait_crop(width, height, &[solo(0.9)]), None);
            assert_eq!(header_crop(width, height), None);
        }
    }

    #[test]
    fn crop_is_cut_to_the_picture() {
        let picture = DynamicImage::new_rgb8(100, 50);
        let size = |crop: CropRect| {
            let cut = crop.apply(&picture);
            (cut.width(), cut.height())
        };
        assert_eq!(size(rect(10, 5, 40, 30)), (40, 30));
        assert_eq!(size(rect(90, 45, 40, 30)), (10, 5));
        assert_eq!(size(rect(200, 200, u32::MAX, u32::MAX)), (0, 0));
    }
}
