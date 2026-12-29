//! Where a portrait and a header are cut.

use image::DynamicImage;

/// Raised when the model or a rule here changes what is cut, so that a stored
/// crop can be told from a current one.
pub const CROP_RULE_VERSION: u32 = 2;
/// The least score that says a picture has a face.
pub(crate) const FACE_THRESHOLD: f32 = 0.6;
/// A face of comparable size needs this score to rule out weaker detections.
const FRAMING_THRESHOLD: f32 = 0.8;
/// Keep enough pixels for the portrait even when the face is distant.
const MIN_PORTRAIT_SIDE: u32 = 224;

/// A known group keeps the whole composition even if only one face is visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    Person,
    Group,
    Unknown,
}

/// How many times larger YuNet's box is than the face size that [`ROOM`] is
/// measured in.
const LARGER: f64 = 1.2;
/// How far the middle of YuNet's box is above the face's own, in face sizes.
const ABOVE: f64 = 0.057;
/// Ignore background faces below this fraction of a known person's largest box.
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

impl Face {
    /// Whether this can be a face at all: a box with an area, a place and a score.
    fn counts(&self) -> bool {
        let numbers = [self.x, self.y, self.width, self.height, self.score];
        numbers.into_iter().all(f32::is_finite)
            && self.width > 0.0
            && self.height > 0.0
            && self.score >= FACE_THRESHOLD
    }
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

/// Whether any of these scores enough to be a face. One that is broken, with no
/// area or with a number that is not finite, is none.
#[must_use]
pub fn has_face(faces: &[Face]) -> bool {
    faces.iter().any(Face::counts)
}

/// A lone face sets the zoom unless the subject is a group. A full-size
/// square can still move along the longer side to keep the faces in view.
#[must_use]
pub fn portrait_crop(
    width: u32,
    height: u32,
    faces: &[Face],
    framing: Framing,
) -> Option<CropRect> {
    let shorter = width.min(height);
    if shorter == 0 {
        return None;
    }
    let (across, down) = (f64::from(width), f64::from(height));
    let size = |face: &Face| (f64::from(face.width) * across).max(f64::from(face.height) * down);
    let faces = faces.iter().filter(|face| face.counts());
    let largest = faces.clone().map(size).fold(0.0, f64::max);
    let comparable = |face: &Face| size(face) >= LIKE * largest;
    let confident = framing != Framing::Group
        && faces
            .clone()
            .any(|face| face.score >= FRAMING_THRESHOLD && comparable(face));
    let faces = faces.filter(|face| !confident || face.score >= FRAMING_THRESHOLD);
    let faces = faces.filter(|face| framing != Framing::Person || comparable(face));
    let mut detected = faces.clone();
    if framing != Framing::Group
        && let Some(face) = detected.next()
        && detected.next().is_none()
    {
        let side = (ROOM * size(face) / LARGER).round() as u32;
        let side = side.max(MIN_PORTRAIT_SIDE);
        if side < shorter {
            let w = f64::from(face.width) * across;
            let h = f64::from(face.height) * down;
            let start = |middle: f64| (middle - f64::from(side) / 2.0).round() as u32;
            let x = start(f64::from(face.x) * across + w / 2.0);
            let y = start(f64::from(face.y) * down + h / 2.0 + ABOVE * h / LARGER);
            return Some(CropRect {
                x: x.min(width - side),
                y: y.min(height - side),
                width: side,
                height: side,
            });
        }
    }
    let (x, y) = if width > height {
        let x = face_offset(faces, Axis::Horizontal, width, shorter);
        (x.unwrap_or((width - shorter) / 2), 0)
    } else {
        let y = face_offset(faces, Axis::Vertical, height, shorter);
        (0, y.unwrap_or((height - shorter) / 2))
    };
    Some(CropRect {
        x,
        y,
        width: shorter,
        height: shorter,
    })
}

enum Axis {
    Horizontal,
    Vertical,
}

/// Place a window along one axis. If the whole span cannot fit, follow
/// the tallest face, preferring the uppermost on a tie even on wide photos.
fn face_offset<'a>(
    faces: impl Iterator<Item = &'a Face> + Clone,
    axis: Axis,
    length: u32,
    window: u32,
) -> Option<u32> {
    let bounds = |face: &Face| {
        let (start, size) = match axis {
            Axis::Horizontal => (face.x, face.width),
            Axis::Vertical => (face.y, face.height),
        };
        let start = f64::from(start) * f64::from(length);
        (start, start + f64::from(size) * f64::from(length))
    };
    let span = faces
        .clone()
        .map(bounds)
        .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))?;
    // Normalized coordinates can put an exact fit a fraction of a pixel over.
    let (start, end) = if (span.1 - span.0).round() <= f64::from(window) {
        span
    } else {
        let tallest = faces.max_by(|a, b| {
            a.height
                .total_cmp(&b.height)
                .then(b.y.total_cmp(&a.y))
                .then(b.x.total_cmp(&a.x))
        })?;
        bounds(tallest)
    };
    let room = f64::from(window) - (end - start);
    let share = match axis {
        Axis::Vertical if room > 0.0 => 0.6,
        _ => 0.5,
    };
    let offset = (start - room * share).round() as u32;
    Some(offset.min(length - window))
}

/// The band to show across the top of a page: as wide as the picture allows and
/// placed around the faces or near the top. `None` when the picture is empty.
#[must_use]
pub fn header_crop(width: u32, height: u32, faces: &[Face]) -> Option<CropRect> {
    if width == 0 || height == 0 {
        return None;
    }
    let crop_width = (f64::from(width).min(f64::from(height) * HEADER_ASPECT)) as u32;
    let crop_height = ((f64::from(width) / HEADER_ASPECT).round() as u32).clamp(1, height);
    let faces = faces.iter().filter(|face| face.counts());
    let y = face_offset(faces, Axis::Vertical, height, crop_height)
        .unwrap_or_else(|| (f64::from(height - crop_height) * HEADER_TOP_SHARE).round() as u32);
    Some(CropRect {
        x: (width - crop_width).div_ceil(2),
        y,
        width: crop_width,
        height: crop_height,
    })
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
        let cut = |width, height| portrait_crop(width, height, &[], Framing::Unknown);
        assert_eq!(cut(1, 1), Some(rect(0, 0, 1, 1)));
        assert_eq!(cut(17, 31), Some(rect(0, 7, 17, 17)));
        assert_eq!(cut(1920, 1080), Some(rect(420, 0, 1080, 1080)));
        assert_eq!(cut(400, 1000), Some(rect(0, 300, 400, 400)));
        assert_eq!(
            portrait_crop(600, 1000, &[solo(0.59)], Framing::Unknown),
            Some(CENTRE)
        );
    }

    #[test]
    fn portrait_is_centred_on_a_single_face() {
        // The face's middle is 0.057 of its size below the box's: (300, 405.7).
        let crop = portrait_crop(1000, 1000, &[solo(0.9)], Framing::Unknown);
        assert_eq!(crop, Some(rect(175, 281, 250, 250)));
    }

    #[test]
    fn portrait_stays_inside_the_picture() {
        let cut = |width, x, y, side| {
            portrait_crop(width, 1000, &[face(x, y, side, 0.9)], Framing::Unknown)
        };
        assert_eq!(cut(1000, 0.0, 0.0, 0.12), Some(rect(0, 0, 250, 250)));
        assert_eq!(cut(1000, 0.88, 0.88, 0.12), Some(rect(750, 750, 250, 250)));
        // A close face takes the whole width, and still sets the height.
        assert_eq!(cut(600, 0.1, 0.1, 0.8), Some(rect(0, 200, 600, 600)));
    }

    #[test]
    fn group_without_faces_keeps_the_centre_square() {
        for faces in [vec![], vec![solo(0.59)]] {
            assert_eq!(
                portrait_crop(600, 1000, &faces, Framing::Group),
                Some(CENTRE)
            );
        }
    }

    #[test]
    fn confident_face_outweighs_a_weak_second_detection() {
        for framing in [Framing::Person, Framing::Unknown] {
            let cut = |first, second| {
                let faces = [solo(first), face(0.6, 0.1, 0.22, second)];
                portrait_crop(1000, 1000, &faces, framing)
            };
            let zoom = Some(rect(175, 281, 250, 250));
            assert_eq!(cut(0.8, 0.65), zoom);
            let faces = [solo(0.8), face(0.6, 0.1, 0.08, 0.65)];
            assert_eq!(portrait_crop(1000, 1000, &faces, framing), zoom);
            assert_eq!(cut(0.95, 0.799), zoom);
            assert_eq!(cut(0.95, 0.8), Some(rect(0, 0, 1000, 1000)));
            assert_eq!(cut(0.79, 0.6), Some(rect(0, 0, 1000, 1000)));
        }
    }

    #[test]
    fn confident_bystander_cannot_displace_a_larger_face() {
        let subject = face(0.15, 0.35, 0.25, 0.75);
        let bystander = face(0.85, 0.4, 0.05, 0.82);
        let alone = portrait_crop(1200, 1000, &[subject], Framing::Person).unwrap();
        assert_eq!(alone.width, 625);
        for faces in [[subject, bystander], [bystander, subject]] {
            let cut = |kind| portrait_crop(1200, 1000, &faces, kind).unwrap();
            assert_eq!(cut(Framing::Person), alone);
            assert_eq!(cut(Framing::Unknown), rect(130, 0, 1000, 1000));
        }
    }

    #[test]
    fn tall_square_leaves_headroom_above_the_top_row() {
        let faces = [face(0.1, 0.2, 0.1, 0.95), face(0.6, 0.3, 0.1, 0.8)];
        for kind in [Framing::Person, Framing::Unknown, Framing::Group] {
            assert_eq!(
                portrait_crop(600, 1200, &faces, kind),
                Some(rect(0, 24, 600, 600))
            );
        }
    }

    #[test]
    fn wide_group_moves_the_full_square_even_for_one_face() {
        let right = face(0.8, 0.25, 0.1, 0.9);
        let other = face(0.6, 0.4, 0.1, 0.65);
        let cut = |faces: &[Face]| portrait_crop(1600, 600, faces, Framing::Group);
        assert_eq!(cut(&[right]), Some(rect(1000, 0, 600, 600)));
        assert_eq!(cut(&[right, other]), Some(rect(900, 0, 600, 600)));
        assert_eq!(cut(&[other, right]), cut(&[right, other]));
        assert_eq!(cut(&[]), Some(rect(500, 0, 600, 600)));
    }

    #[test]
    fn group_span_that_fits_to_the_pixel_keeps_both_edges() {
        let faces = [face(0.1, 0.4, 0.1, 0.9), face(0.6, 0.4, 0.1, 0.9)];
        let crop = portrait_crop(1000, 600, &faces, Framing::Group);
        assert_eq!(crop, Some(rect(100, 0, 600, 600)));
    }

    #[test]
    fn separated_faces_follow_the_tallest_then_uppermost() {
        let left = face(0.1, 0.4, 0.15, 0.9);
        let high = face(0.8, 0.1, 0.15, 0.9);
        let cut = |faces: &[Face]| portrait_crop(1600, 600, faces, Framing::Group);
        assert_eq!(cut(&[left, high]), cut(&[high]));
        assert_eq!(cut(&[high, left]), cut(&[high]));
        let tall = Face {
            height: 0.25,
            ..left
        };
        assert_eq!(cut(&[tall, high]), cut(&[tall]));
    }

    #[test]
    fn spectator_does_not_displace_a_known_person() {
        let prominent = Face {
            x: 80.0 / 1920.0,
            y: 0.35,
            width: 260.0 / 1920.0,
            height: 260.0 / 1080.0,
            score: 0.95,
        };
        let spectator = Face {
            x: 0.85,
            y: 0.5,
            width: 25.0 / 1920.0,
            height: 25.0 / 1080.0,
            score: 0.81,
        };
        let alone = portrait_crop(1920, 1080, &[prominent], Framing::Person).unwrap();
        assert_eq!((alone.x, alone.width), (0, 542));
        for faces in [[prominent, spectator], [spectator, prominent]] {
            let cut = |kind| portrait_crop(1920, 1080, &faces, kind).unwrap();
            assert_eq!(cut(Framing::Person), alone);
            assert_eq!(cut(Framing::Unknown), rect(0, 0, 1080, 1080));
            assert_eq!(cut(Framing::Group), rect(0, 0, 1080, 1080));
        }
    }

    #[test]
    fn header_keeps_a_whole_face_instead_of_the_gap() {
        let high = face(0.2, 0.05, 0.15, 0.95);
        let low = face(0.3, 0.8, 0.15, 0.9);
        let cut = |faces: &[Face]| header_crop(900, 900, faces).unwrap();
        assert_eq!(cut(&[low, high]), cut(&[high]));
        assert_eq!(cut(&[high, low]), rect(0, 0, 900, 300));
        let large = face(0.6, 0.68, 0.25, 0.9);
        assert_eq!(cut(&[high, large]), cut(&[large]));
        assert_eq!(
            cut(&[high, low, large, face(0.7, 0.05, 0.15, 0.9)]),
            cut(&[large])
        );
        let large_high = face(0.1, 0.1, 0.24, 0.9);
        assert_eq!(cut(&[large_high, low]), cut(&[large_high]));
        let close = face(0.4, 0.0, 0.5, 0.9);
        assert_eq!(cut(&[close, low]), cut(&[close]));
    }

    #[test]
    fn close_face_taller_than_the_band_outweighs_a_spectator() {
        let main = face(0.2, 0.1, 538.0 / 1200.0, 0.95);
        let spectator = face(0.8, 0.85, 87.0 / 1200.0, 0.8);
        for faces in [[main, spectator], [spectator, main]] {
            let band = header_crop(1600, 1200, &faces).unwrap();
            assert_eq!(band.height, 533);
            assert!((122..=123).contains(&band.y), "{band:?}");
        }
    }

    #[test]
    fn distant_face_keeps_enough_pixels_within_bounds() {
        let cut =
            |width, x| portrait_crop(width, 1000, &[face(x, 0.49, 0.02, 0.6)], Framing::Person);
        assert_eq!(cut(1000, 0.49), Some(rect(388, 389, 224, 224)));
        assert_eq!(cut(1000, 0.98), Some(rect(776, 389, 224, 224)));
        assert_eq!(cut(170, 0.49), Some(rect(0, 400, 170, 170)));
    }

    #[test]
    fn header_leaves_headroom_above_high_and_low_faces() {
        for y in [0.03, 0.75] {
            let faces = [face(0.1, y, 0.10, 0.9), face(0.6, y + 0.08, 0.10, 0.6)];
            let band = header_crop(900, 1000, &faces).unwrap();
            assert_eq!((band.width, band.height), (900, 300));
            assert!((band.y as f32) < y * 1000.0);
            assert!((band.y + band.height) as f32 >= (y + 0.18) * 1000.0);
        }
        let mut faces = broken();
        faces.push(solo(0.59));
        assert_eq!(header_crop(900, 900, &faces), Some(rect(0, 60, 900, 300)));
    }

    /// Faces that score 0.9 and are none.
    fn broken() -> Vec<Face> {
        let good = solo(0.9);
        let mut broken = vec![
            Face { width: 0.0, ..good },
            Face {
                height: 0.0,
                ..good
            },
            face(0.24, 0.34, 0.0, 0.9),
            face(0.24, 0.34, -0.12, 0.9),
        ];
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            broken.extend([
                Face { x: value, ..good },
                Face { y: value, ..good },
                Face {
                    width: value,
                    ..good
                },
                Face {
                    height: value,
                    ..good
                },
                Face {
                    score: value,
                    ..good
                },
            ]);
        }
        broken
    }

    #[test]
    fn broken_face_does_not_hide_a_valid_one() {
        let valid = face(0.6, 0.6, 0.12, 0.7);
        for broken in broken() {
            for faces in [[broken, valid], [valid, broken]] {
                let crop = portrait_crop(1000, 1000, &faces, Framing::Unknown);
                assert_eq!(crop, Some(rect(535, 541, 250, 250)), "{broken:?}");
                assert!(has_face(&faces));
            }
        }
    }

    #[test]
    fn broken_face_alone_gives_centre_square() {
        for broken in broken() {
            assert_eq!(
                portrait_crop(600, 1000, &[broken], Framing::Unknown),
                Some(CENTRE),
                "{broken:?}"
            );
            assert!(!has_face(&[broken]), "{broken:?}");
        }
    }

    #[test]
    fn broken_face_still_gives_a_crop_inside_the_picture() {
        for value in [f32::NAN, f32::INFINITY, f32::MIN, f32::MAX, -1.0, 0.0] {
            for (width, height) in [(1, 1), (17, 31), (1920, 1080), (u32::MAX, u32::MAX)] {
                let crop = portrait_crop(
                    width,
                    height,
                    &[face(value, value, value, 0.9)],
                    Framing::Unknown,
                )
                .unwrap();
                assert!(crop.width >= 1 && crop.width == crop.height);
                assert!(crop.x <= width - crop.width && crop.y <= height - crop.height);
                let band = header_crop(width, height, &[face(value, value, value, 0.9)]).unwrap();
                assert!(band.width > 0 && band.height > 0);
                assert!(band.x <= width - band.width && band.y <= height - band.height);
            }
        }
    }

    #[test]
    fn header_is_three_to_one_and_a_tenth_down() {
        assert_eq!(header_crop(1920, 1080, &[]), Some(rect(0, 44, 1920, 640)));
        assert_eq!(header_crop(900, 900, &[]), Some(rect(0, 60, 900, 300)));
        assert_eq!(header_crop(600, 1000, &[]), Some(rect(0, 80, 600, 200)));
        assert_eq!(header_crop(3000, 1000, &[]), Some(rect(0, 0, 3000, 1000)));
        assert_eq!(header_crop(4000, 1000, &[]), Some(rect(500, 0, 3000, 1000)));
    }

    #[test]
    fn header_of_a_tiny_picture_is_inside_it() {
        assert_eq!(header_crop(1, 1, &[]), Some(rect(0, 0, 1, 1)));
        assert_eq!(header_crop(17, 31, &[]), Some(rect(0, 3, 17, 6)));
        assert_eq!(header_crop(1, 1000, &[]), Some(rect(0, 100, 1, 1)));
        assert_eq!(header_crop(1000, 1, &[]), Some(rect(499, 0, 3, 1)));
    }

    #[test]
    fn empty_picture_has_no_crop() {
        for (width, height) in [(0, 0), (0, 10), (10, 0)] {
            assert_eq!(
                portrait_crop(width, height, &[solo(0.9)], Framing::Unknown),
                None
            );
            assert_eq!(header_crop(width, height, &[]), None);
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
