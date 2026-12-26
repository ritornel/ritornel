//! Finds the faces in a picture, and says where to cut its portrait and header.
//!
//! [`Detector`] finds where faces are, and never whose they are: nothing is
//! recognised, compared or kept. [`portrait_crop`] and [`header_crop`] are
//! plain geometry and need no picture.

mod detector;
mod geometry;

pub use detector::{Detector, Error, PortraitAnalysis};
pub use geometry::{
    CROP_RULE_VERSION, CropRect, FACE_THRESHOLD, FRAMING_THRESHOLD, Face, has_face, header_crop,
    portrait_crop,
};
