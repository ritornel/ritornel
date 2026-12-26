//! Finds faces with YuNet, a small neural network. `models/README.md` says
//! where it comes from.

use std::fmt;
use std::sync::Arc;

use image::{DynamicImage, imageops::FilterType};
use rten::{Model, ModelOptions, NodeId, RunOptions, ThreadPool};
use rten_tensor::{NdTensor, prelude::*};

use crate::geometry::{CropRect, Face, has_face, portrait_crop};

static YUNET: &[u8] = include_bytes!("../models/face_detection_yunet_2026may.onnx");

/// The longer edge of each look at a picture. YuNet was trained on faces of 10
/// to 300 pixels, so a close portrait is also looked at small.
const LONGEST: [u32; 2] = [640, 256];
/// The model halves its input five times, so each edge is a multiple of this.
const STEP: u32 = 32;
/// The sizes of the cells that the model looks for faces in, in pixels.
const STRIDES: [usize; 3] = [8, 16, 32];
/// Kept low: the rules for a crop decide what counts as a face.
const YUNET_LEAST: f32 = 0.3;
/// Two boxes that share this much are of one face.
const OVERLAP: f32 = 0.3;

/// Why faces could not be looked for.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The picture has no pixels.
    EmptyImage,
    /// The model did not load or run.
    Model(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::EmptyImage => f.write_str("the picture has no pixels"),
            Error::Model(error) => write!(f, "the face detector failed: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::EmptyImage => None,
            Error::Model(error) => Some(error.as_ref()),
        }
    }
}

fn model_error(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Model(Box::new(error))
}

/// What a picture is as a portrait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortraitAnalysis {
    /// Whether it has a face at all.
    pub has_face: bool,
    /// The square to show of it.
    pub crop: CropRect,
}

/// A face detector. Making one reads the model, so make it once and keep it.
/// The model runs on one thread, however many callers share the detector.
///
/// **Give it the whole picture**, at the full resolution it was decoded at and
/// already turned the way its EXIF orientation says. It misses faces in a
/// thumbnail and faces that lie on their side, and what it returns is in the
/// coordinates of the picture that it was given.
pub struct Detector {
    model: Model,
    input: NodeId,
    /// The `cls`, `obj` and `bbox` heads, each at every one of [`STRIDES`].
    outputs: Vec<NodeId>,
    options: RunOptions,
}

impl fmt::Debug for Detector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Detector").finish_non_exhaustive()
    }
}

impl Detector {
    pub fn new() -> Result<Detector, Error> {
        // The operators that the model uses, and no others.
        let operators = rten::op_registry!(
            Add, Conv, MaxPool, Relu, Reshape, Resize, Sigmoid, Transpose
        );
        let model = ModelOptions::with_ops(operators)
            .load_static_slice(YUNET)
            .map_err(model_error)?;
        let input = model.node_id("input").map_err(model_error)?;
        let outputs = ["cls", "obj", "bbox"]
            .iter()
            .flat_map(|head| STRIDES.map(|stride| format!("{head}_{stride}")))
            .map(|name| model.node_id(&name))
            .collect::<Result<_, _>>()
            .map_err(model_error)?;
        let one_thread = Arc::new(ThreadPool::with_num_threads(1));
        Ok(Detector {
            model,
            input,
            outputs,
            options: RunOptions::default().with_thread_pool(Some(one_thread)),
        })
    }

    /// Where the faces are, the largest first. Some score too little to count
    /// for [`has_face`].
    pub fn detect(&self, image: &DynamicImage) -> Result<Vec<Face>, Error> {
        if image.width() == 0 || image.height() == 0 {
            return Err(Error::EmptyImage);
        }
        let mut faces = Vec::new();
        for longest in LONGEST {
            faces.extend(self.look(image, longest)?);
        }
        Ok(separate(faces))
    }

    /// Whether the picture has a face, and the square to show of it.
    pub fn analyze_portrait(&self, image: &DynamicImage) -> Result<PortraitAnalysis, Error> {
        let faces = self.detect(image)?;
        let crop = portrait_crop(image.width(), image.height(), &faces);
        Ok(PortraitAnalysis {
            has_face: has_face(&faces),
            crop: crop.ok_or(Error::EmptyImage)?,
        })
    }

    /// One look, with the picture in the top left corner of the smallest input
    /// that holds it.
    fn look(&self, image: &DynamicImage, longest: u32) -> Result<Vec<Face>, Error> {
        let scale = longest as f32 / image.width().max(image.height()) as f32;
        let edge = |whole: u32| ((whole as f32 * scale).round() as u32).clamp(1, longest);
        let (width, height) = (edge(image.width()), edge(image.height()));
        let small = image
            .resize_exact(width, height, FilterType::Triangle)
            .to_rgb8();
        let columns = width.next_multiple_of(STEP) as usize;
        let rows = height.next_multiple_of(STEP) as usize;
        let mut input = NdTensor::<f32, 4>::zeros([1, 3, rows, columns]);
        for (x, y, pixel) in small.enumerate_pixels() {
            let [red, green, blue] = pixel.0;
            for (channel, value) in [blue, green, red].into_iter().enumerate() {
                if let Some(at) = input.get_mut([0, channel, y as usize, x as usize]) {
                    *at = f32::from(value);
                }
            }
        }

        let inputs = vec![(self.input, input.view().into())];
        let heads = self
            .model
            .run(inputs, &self.outputs, Some(self.options.clone()))
            .map_err(model_error)?
            .into_iter()
            .map(NdTensor::<f32, 3>::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(model_error)?;
        let (classes, rest) = heads.split_at(STRIDES.len());
        let (objects, boxes) = rest.split_at(STRIDES.len());

        let mut faces = Vec::new();
        for (((stride, class), object), boxes) in
            STRIDES.into_iter().zip(classes).zip(objects).zip(boxes)
        {
            let columns = columns / stride;
            let stride = stride as f32;
            for cell in 0..class.size(1) {
                let likely = |head: &NdTensor<f32, 3>| head[[0, cell, 0]].clamp(0.0, 1.0);
                let score = (likely(class) * likely(object)).sqrt();
                if score >= YUNET_LEAST {
                    let part = |at: usize| boxes[[0, cell, at]];
                    let x = ((cell % columns) as f32 + part(0)) * stride;
                    let y = ((cell / columns) as f32 + part(1)) * stride;
                    let half_width = part(2).exp() * stride / 2.0;
                    let half_height = part(3).exp() * stride / 2.0;
                    let across = |x: f32| (x / width as f32).clamp(0.0, 1.0);
                    let down = |y: f32| (y / height as f32).clamp(0.0, 1.0);
                    let (left, top) = (across(x - half_width), down(y - half_height));
                    faces.push(Face {
                        x: left,
                        y: top,
                        width: across(x + half_width) - left,
                        height: down(y + half_height) - top,
                        score,
                    });
                }
            }
        }
        Ok(faces)
    }
}

/// The surest box of each face, the largest first.
fn separate(mut faces: Vec<Face>) -> Vec<Face> {
    faces.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Face> = Vec::new();
    for face in faces {
        if area(&face) > 0.0 && kept.iter().all(|other| overlap(&face, other) < OVERLAP) {
            kept.push(face);
        }
    }
    kept.sort_by(|a, b| area(b).total_cmp(&area(a)));
    kept
}

fn area(face: &Face) -> f32 {
    face.width * face.height
}

/// How much two boxes share, as a part of what both cover. Where one is mostly
/// inside the other, as when a close portrait is seen at both sizes, it is the
/// part of the smaller one instead.
fn overlap(one: &Face, other: &Face) -> f32 {
    let across = (one.x + one.width).min(other.x + other.width) - one.x.max(other.x);
    let down = (one.y + one.height).min(other.y + other.height) - one.y.max(other.y);
    if across <= 0.0 || down <= 0.0 {
        return 0.0;
    }
    let shared = across * down;
    let inside = shared / area(one).min(area(other));
    if inside > 0.7 {
        inside
    } else {
        shared / (area(one) + area(other) - shared)
    }
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage};
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::geometry::FRAMING_THRESHOLD;

    /// A plain picture with drawn faces, each 240 by 320 pixels around its middle.
    fn drawn(width: u32, height: u32, middles: &[(f32, f32)]) -> DynamicImage {
        const DARK: [u8; 3] = [50, 35, 30];
        // Each part's place from the middle, its radii and its colour, the top one first.
        const PARTS: [([f32; 4], [u8; 3]); 10] = [
            ([-10.0, 50.0, 5.0, 4.0], DARK),
            ([10.0, 50.0, 5.0, 4.0], DARK),
            ([0.0, 35.0, 14.0, 22.0], [197, 151, 123]),
            ([0.0, 95.0, 38.0, 11.0], [170, 70, 70]),
            ([-50.0, -25.0, 10.0, 10.0], DARK),
            ([50.0, -25.0, 10.0, 10.0], DARK),
            ([-50.0, -25.0, 24.0, 11.0], [245, 245, 245]),
            ([50.0, -25.0, 24.0, 11.0], [245, 245, 245]),
            ([0.0, 0.0, 120.0, 160.0], [224, 172, 140]),
            ([0.0, -50.0, 150.0, 180.0], DARK),
        ];
        DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |x, y| {
            let part = middles.iter().find_map(|(middle_x, middle_y)| {
                PARTS.iter().find(|([left, top, across, down], _)| {
                    let x = (x as f32 - middle_x - left) / across;
                    let y = (y as f32 - middle_y - top) / down;
                    x * x + y * y <= 1.0
                })
            });
            Rgb(part.map_or([70, 90, 120], |(_, colour)| *colour))
        }))
    }

    fn face(x: f32, width: f32, score: f32) -> Face {
        Face {
            x,
            y: 0.0,
            width,
            height: 0.1,
            score,
        }
    }

    #[test]
    fn model_is_the_published_one() {
        let hash: String = Sha256::digest(YUNET)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            hash,
            "ebafce4e3c118d6554634be5c27ab333b4c047a9a8c3faf1d7cf93101c22f0f0"
        );
    }

    #[test]
    fn plain_picture_has_no_face() {
        let detector = Detector::new().unwrap();
        for (width, height) in [(1, 1), (17, 31), (1920, 1080), (400, 1000), (3000, 2)] {
            let shaded = RgbImage::from_fn(width, height, |x, y| {
                Rgb([(x * 255 / width) as u8, (y * 255 / height) as u8, 90])
            });
            let analysis = detector.analyze_portrait(&shaded.into()).unwrap();
            assert!(!analysis.has_face, "{width} by {height}");
            assert_eq!(Some(analysis.crop), portrait_crop(width, height, &[]));
        }
    }

    #[test]
    fn empty_picture_is_an_error() {
        let detector = Detector::new().unwrap();
        for (width, height) in [(0, 0), (0, 10), (10, 0)] {
            let empty = DynamicImage::new_rgb8(width, height);
            assert!(matches!(detector.detect(&empty), Err(Error::EmptyImage)));
        }
    }

    #[test]
    fn model_error_keeps_its_source() {
        let error = model_error(fmt::Error);
        let source = std::error::Error::source(&error).unwrap();
        assert!(source.is::<fmt::Error>());
        assert!(std::error::Error::source(&Error::EmptyImage).is_none());
    }

    #[test]
    fn drawn_face_is_found_where_it_is() {
        let picture = drawn(1500, 900, &[(1000.0, 400.0)]);
        let detector = Detector::new().unwrap();
        for picture in [picture.clone(), picture.to_rgba8().into()] {
            let faces = detector.detect(&picture).unwrap();
            let [face] = faces.as_slice() else {
                panic!("one face was drawn: {faces:?}")
            };
            assert!(face.score >= FRAMING_THRESHOLD, "{face:?}");
            let middle_x = (face.x + face.width / 2.0) * 1500.0;
            let middle_y = (face.y + face.height / 2.0) * 900.0;
            assert!((middle_x - 1000.0).abs() < 25.0, "{middle_x}");
            assert!((middle_y - 400.0).abs() < 50.0, "{middle_y}");

            let analysis = detector.analyze_portrait(&picture).unwrap();
            assert!(analysis.has_face);
            assert_eq!(Some(analysis.crop), portrait_crop(1500, 900, &faces));
            assert!(analysis.crop.width < 900, "{:?}", analysis.crop);
        }
    }

    #[test]
    fn two_drawn_faces_give_the_centre_square() {
        let picture = drawn(1500, 900, &[(400.0, 450.0), (1100.0, 450.0)]);
        let detector = Detector::new().unwrap();
        assert_eq!(detector.detect(&picture).unwrap().len(), 2);
        let analysis = detector.analyze_portrait(&picture).unwrap();
        assert!(analysis.has_face);
        assert_eq!(Some(analysis.crop), portrait_crop(1500, 900, &[]));
    }

    #[test]
    fn surest_box_of_each_face_is_kept_largest_first() {
        let (sure, unsure) = (face(0.0, 0.1, 0.9), face(0.02, 0.1, 0.8));
        let (inside, apart) = (face(0.0, 0.02, 0.7), face(0.5, 0.2, 0.4));
        assert_eq!(separate(vec![unsure, inside, apart, sure]), [apart, sure]);
        // Boxes that share less than OVERLAP are two faces, and an empty one is none.
        let beside = face(0.06, 0.1, 0.8);
        assert_eq!(separate(vec![beside, sure]).len(), 2);
        assert!(separate(vec![face(0.0, 0.0, 0.9)]).is_empty());
    }

    #[test]
    fn detector_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<Detector>();
    }
}
